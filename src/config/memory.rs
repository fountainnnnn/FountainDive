//! Profile-scoped persistent memory in the FountainDive configuration directory.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    path::{Path, PathBuf},
};

use super::credentials;

super::local_id!(MemoryProfileId);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub profile: MemoryProfileId,
    /// Explicit reload for the opening turn only. Never persist reference data in settings.
    #[serde(skip)]
    pub snapshot: Option<MemorySnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MemoryRevision(pub u64);

/// Local reference data. Neither the text nor the revision grants write authority.
#[derive(Clone, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub profile: MemoryProfileId,
    pub revision: MemoryRevision,
    pub text: String,
}

impl std::fmt::Debug for MemorySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySnapshot")
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

/// Immutable replacement prefix for a drained epoch. Its contents are local
/// reference data and must never be included in event diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct EpochSnapshot {
    pub execution_mode: crate::control::ExecutionMode,
    pub anchors: crate::models::brain::history::PinnedAnchors,
    pub summary: String,
    pub memory: Option<MemorySnapshot>,
}

impl std::fmt::Debug for EpochSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochSnapshot")
            .field("execution_mode", &self.execution_mode)
            .field("memory_revision", &self.memory.as_ref().map(|m| m.revision))
            .finish_non_exhaustive()
    }
}

pub struct MemoryStore {
    path: PathBuf,
    profile: MemoryProfileId,
}

fn contains_sensitive_memory(text: &str) -> bool {
    if super::looks_secret(text) {
        return true;
    }
    text.to_ascii_lowercase().lines().any(|line| {
        if line
            .split_once("-----begin ")
            .is_some_and(|(_, rest)| rest.contains("private key-----"))
            || line.match_indices("bearer ").any(|(pos, prefix)| {
                !line[..pos].ends_with(char::is_alphanumeric)
                    && !line[pos + prefix.len()..].trim().is_empty()
            })
        {
            return true;
        }
        line.match_indices(['=', ':']).any(|(pos, _)| {
            let value = line[pos + 1..].trim_start();
            if value.is_empty() || value.starts_with("\"\"") || value.starts_with("''") {
                return false;
            }
            let key = line[..pos]
                .trim_end()
                .trim_end_matches(['\'', '"'])
                .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
                .next()
                .unwrap_or_default();
            matches!(
                key,
                "password"
                    | "passwd"
                    | "passphrase"
                    | "secret"
                    | "api_key"
                    | "apikey"
                    | "token"
                    | "access_token"
                    | "auth_token"
                    | "authorization"
                    | "refresh_token"
                    | "private_key"
                    | "client_secret"
            )
        })
    })
}

impl MemoryStore {
    pub const MAX_CHARS: usize = 1_500;

    /// The caller supplies FountainDive's config root. Never search the working directory.
    pub fn new(config_dir: impl AsRef<Path>, profile: &MemoryProfileId) -> io::Result<Self> {
        let root = config_dir.as_ref();
        if !root.is_absolute()
            || root
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected absolute config directory",
            ));
        }
        Ok(Self {
            profile: profile.clone(),
            path: root
                .join("memory")
                .join(profile.as_str())
                .with_extension("md"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> io::Result<fs::File> {
        let dir = self.path.parent().unwrap();
        // Scope link rejection to FountainDive's config and memory boundaries so
        // OS-level directory links (such as macOS /var -> /private/var) work.
        if let Some(root) = dir.parent() {
            reject_link(root)?;
        }
        reject_link(dir)?;
        fs::create_dir_all(dir)?;
        reject_link(&credentials::sibling(&self.path, "lock"))?;
        credentials::lock(&self.path)
    }

    fn validate(text: &str) -> io::Result<()> {
        if text.chars().count() > Self::MAX_CHARS
            || text.contains('\0')
            || contains_sensitive_memory(text)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Memory exceeds 1500 characters or contains sensitive or invalid text",
            ));
        }
        Ok(())
    }

    fn read_private(path: &Path) -> io::Result<Option<(String, fs::Metadata)>> {
        let Some(meta) = reject_link(path)? else {
            return Ok(None);
        };
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = fs::File::open(path)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let uid = std::process::Command::new("/usr/bin/id")
                .arg("-u")
                .output()?;
            if !uid.status.success()
                || String::from_utf8_lossy(&uid.stdout).trim() != meta.uid().to_string()
                || meta.mode() & 0o777 != 0o600
                || meta.nlink() != 1
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        #[cfg(windows)]
        check_owner_acl(path)?;
        let mut text = String::new();
        file.take((Self::MAX_CHARS * 4 + 1) as u64)
            .read_to_string(&mut text)?;
        Self::validate(&text)?;
        Ok(Some((text, meta)))
    }

    fn read_locked(&self) -> io::Result<MemorySnapshot> {
        let mut hash = DefaultHasher::new();
        let text = if let Some((text, meta)) = Self::read_private(&self.path)? {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.ino().hash(&mut hash);
            }
            meta.modified()?.hash(&mut hash);
            text.hash(&mut hash);
            text
        } else {
            String::new()
        };
        Ok(MemorySnapshot {
            profile: self.profile.clone(),
            revision: MemoryRevision(hash.finish()),
            text,
        })
    }

    pub fn load(&self) -> io::Result<MemorySnapshot> {
        let _guard = self.lock()?;
        self.read_locked()
    }

    /// Edit a private copy without holding the profile lock while the editor runs.
    /// If saving fails, the error includes the validated copy's path.
    pub fn edit_with<F>(&self, editor: F) -> io::Result<MemorySnapshot>
    where
        F: FnOnce(&Path) -> io::Result<()>,
    {
        let snapshot = self.load()?;
        let draft = credentials::sibling(&self.path, format!("{}.md", uuid::Uuid::new_v4()));
        credentials::write_new(&draft, snapshot.text.as_bytes())?;
        let result = match editor(&draft).and_then(|()| Self::read_private(&draft)) {
            Err(error) => Err(error),
            Ok(None) => Err(io::ErrorKind::NotFound.into()),
            Ok(Some((text, _))) if text == snapshot.text => Ok(snapshot),
            Ok(Some((text, _))) => match self.replace(snapshot.revision, &text) {
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error} Your edits are saved in {}", draft.display()),
                    ));
                }
                saved => saved,
            },
        };
        let cleanup = fs::remove_file(&draft);
        let saved = result?;
        cleanup?;
        Ok(saved)
    }

    /// Run an executable path or a command with whitespace-separated arguments.
    /// The draft path is always a separate argument. No shell interprets it.
    pub fn edit_in_editor(&self, editor_cmd: &str) -> io::Result<MemorySnapshot> {
        let editor_cmd = editor_cmd.trim();
        if editor_cmd.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (program, args) = if Path::new(editor_cmd).is_file() {
            (editor_cmd, "")
        } else {
            editor_cmd
                .split_once(char::is_whitespace)
                .unwrap_or((editor_cmd, ""))
        };
        self.edit_with(|path| {
            let status = std::process::Command::new(program)
                .args(args.split_whitespace())
                .arg(path)
                .stdout(std::process::Stdio::from(std::io::stderr()))
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("Memory editor failed ({status})")));
            }
            Ok(())
        })
    }

    pub(crate) fn append(&self, entry: &str) -> io::Result<MemorySnapshot> {
        if entry.trim().is_empty() || entry.contains(['\r', '\n']) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let old = self.load()?;
        let mut lines: Vec<_> = old.text.lines().collect();
        lines.push(entry);
        self.replace(old.revision, &lines.join("\n"))
    }

    pub(crate) fn forget(
        &self,
        revision: Option<MemoryRevision>,
        index: usize,
    ) -> io::Result<MemorySnapshot> {
        let old = self.load()?;
        if revision.is_some_and(|expected| expected != old.revision) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut lines: Vec<_> = old.text.lines().collect();
        if index >= lines.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        lines.remove(index);
        self.replace(old.revision, &lines.join("\n"))
    }

    /// Re-read the live file under the lock after editing a private copy.
    pub fn replace(&self, expected: MemoryRevision, text: &str) -> io::Result<MemorySnapshot> {
        Self::validate(text)?;
        let _guard = self.lock()?;
        if self.read_locked()?.revision != expected {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Memory changed while editing. Reload before saving.",
            ));
        }
        credentials::replace(&self.path, text.as_bytes())?;
        self.read_locked()
    }
}

fn reject_link(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    if meta.is_symlink() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Some(meta))
}

#[cfg(windows)]
fn check_owner_acl(path: &Path) -> io::Result<()> {
    // See credentials::owner_acl: keep a PowerShell 7 PSModulePath out of 5.1.
    let status = std::process::Command::new("powershell.exe")
        .env_remove("PSModulePath")
        .args(["-NoProfile", "-NonInteractive", "-Command", r#"
        $ErrorActionPreference = 'Stop'
        $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
        $acl = Get-Acl -LiteralPath $env:FOUNTAINDIVE_ACL_PATH
        if (!$acl.AreAccessRulesProtected -or $acl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $sid) {exit 1}
        foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
            if ($rule.IdentityReference -ne $sid) {exit 1}
        }
        "#]).env("FOUNTAINDIVE_ACL_PATH", path).status()?;
    if !status.success() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
