use fountaindive::config::{MemoryProfileId, MemoryStore};
use std::{fs, io};

#[test]
fn editor_commits_a_private_copy_and_removes_it_after_saving() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let mut draft = None;
    let saved = store
        .edit_with(|path| {
            assert_ne!(path, store.path());
            assert_eq!(path.parent(), store.path().parent());
            assert_eq!(fs::read_to_string(path)?, "original");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
            }
            draft = Some(path.to_owned());
            fs::write(path, "updated")?;
            assert_eq!(fs::read_to_string(store.path())?, "original");
            Ok(())
        })
        .unwrap();
    assert_ne!(saved.revision, initial.revision);
    assert_eq!(saved.text, "updated");
    assert!(store.load().unwrap() == saved);
    assert!(!draft.unwrap().exists());
}

#[test]
fn unchanged_editor_does_not_create_a_missing_profile_or_rewrite_an_existing_one() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store.load().unwrap();
    let unchanged = store.edit_with(|_| Ok(())).unwrap();
    assert!(!store.path().exists());
    assert!(unchanged == initial);
    let saved = store.replace(initial.revision, "same").unwrap();
    let mut draft = None;
    let unchanged = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "same")
        })
        .unwrap();
    assert!(unchanged == saved);
    assert!(store.load().unwrap() == saved);
    assert!(!draft.unwrap().exists());
}

#[test]
fn editor_conflict_preserves_the_live_file_and_reports_the_draft_path() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let mut draft = None;
    let error = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "my edits")?;
            store.replace(initial.revision, "concurrent edit")?;
            Ok(())
        })
        .err()
        .unwrap();
    let draft = draft.unwrap();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(error.to_string().contains(&draft.display().to_string()));
    assert_eq!(store.load().unwrap().text, "concurrent edit");
    assert_eq!(fs::read_to_string(draft).unwrap(), "my edits");
}

#[test]
fn editor_keeps_validated_draft_when_live_path_becomes_unreadable() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let mut draft = None;
    let error = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "my edits")?;
            fs::create_dir(store.path())
        })
        .err()
        .unwrap();
    let draft = draft.unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(&draft.display().to_string()));
    assert_eq!(fs::read_to_string(draft).unwrap(), "my edits");
}

#[cfg(unix)]
#[test]
fn editor_command_checks_exit_status_and_passes_the_draft_as_one_argument() {
    let root = tempfile::tempdir().unwrap();
    let store =
        MemoryStore::new(root.path().join("config with spaces"), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let script = root.path().join("editor");
    fs::write(
        &script,
        r#"
        printf '%s' "$2" > "$0.path"
        printf '%s' updated > "$2" || exit 1
        exit "$1"
    "#,
    )
    .unwrap();
    let result = store.edit_in_editor(&format!("sh {} 9", script.display()));
    assert!(result.is_err());
    assert!(store.load().unwrap() == initial);
    let draft = fs::read_to_string(script.with_extension("path")).unwrap();
    assert!(!std::path::Path::new(&draft).exists());
    let saved = store
        .edit_in_editor(&format!("sh {} 0", script.display()))
        .unwrap();
    assert_eq!(saved.text, "updated");
    assert!(store.load().unwrap() == saved);
}

#[test]
fn memory_rejects_private_keys_and_credential_values_but_allows_prose() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    for text in [
        "-----BEGIN PRIVATE KEY-----",
        "-----begin RSA private key-----",
        "Authorization: Basic abc123",
        "Authorization=Basic example",
        "token=example",
        r#"{"TOKEN": "example"}"#,
        "auth_token=example",
        "AUTH_TOKEN: example",
        "Bearer abc123",
        "请求头：bEaReR abc123",
        "password=example",
        "Passwd : example",
        "PassPhrase=example",
        "secret: example",
        "api_key: example",
        "apiKey=example",
        "access_token=example",
        "refresh_token:example",
        "private_key = example",
        r#"{"client_secret": "example"}"#,
    ] {
        let error = store.replace(revision, text).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains(text));
    }
    let prose = concat!(
        "Use a password manager. Keep the API key secret.\nPassword:  \nNo credentials.\n",
        "The torchbearer leads the parade.\n",
        "Authorization=  \nauth_token: ''\n",
        r#"{"api_key":""}"#,
    );
    assert_eq!(store.replace(revision, prose).unwrap().text, prose);
}

#[test]
fn editor_discards_invalid_drafts_without_overwriting_memory() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    for text in [
        "token=sk-test-secret".into(),
        "界".repeat(1501),
        "bad\0text".into(),
    ] {
        let mut draft = None;
        let result = store.edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, &text)
        });
        let error = result.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains(&text));
        assert!(!draft.unwrap().exists());
        assert!(store.load().unwrap() == initial);
    }
    let removed = store.edit_with(|path| fs::remove_file(path));
    assert_eq!(removed.err().unwrap().kind(), io::ErrorKind::NotFound);
    assert!(store.load().unwrap() == initial);
}

#[cfg(unix)]
#[test]
fn editor_rechecks_links_and_permissions_after_the_editor_returns() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    for change in ["symlink", "hardlink", "public"] {
        let mut draft = None;
        let result = store.edit_with(|path| {
            draft = Some(path.to_owned());
            if change == "public" {
                return fs::set_permissions(path, fs::Permissions::from_mode(0o644));
            }
            fs::remove_file(path)?;
            if change == "symlink" {
                symlink(store.path(), path)
            } else {
                fs::hard_link(store.path(), path)
            }
        });
        assert_eq!(
            result.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!draft.unwrap().exists());
        assert!(store.load().unwrap() == initial);
    }
}

#[test]
fn editor_cannot_overwrite_an_external_edit() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &MemoryProfileId::default()).unwrap();
    let initial = store.load().unwrap();
    assert!(initial.text.is_empty());
    let saved = store.replace(initial.revision, &"界".repeat(1500)).unwrap();
    assert_eq!(store.load().unwrap().text, saved.text);
    std::fs::write(store.path(), "external").unwrap();
    assert!(store.replace(saved.revision, "stale").is_err());
    let current = store.load().unwrap();
    assert_eq!(current.text, "external");
    assert!(store.replace(current.revision, &"界".repeat(1501)).is_err());
    assert!(
        store
            .replace(current.revision, "token=sk-test-secret")
            .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            store.path().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn refuses_links_at_each_memory_boundary() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(dir.path(), &Default::default()).unwrap();
    let root = dir.path().join("memory");
    symlink(outside.path(), &root).unwrap();
    assert!(store.load().is_err());
    assert_eq!(outside.path().read_dir().unwrap().count(), 0);
    std::fs::remove_file(&root).unwrap();
    let initial = store.load().unwrap();
    symlink(outside.path().join("data"), store.path()).unwrap();
    assert!(store.replace(initial.revision, "no").is_err());
    assert!(store.load().is_err());
}

#[test]
fn compacted_outcomes_preserve_completion_before_evicting_objectives() {
    use fountaindive::models::brain::history::{EpochRotationReason, SessionMemory};
    let mut session = SessionMemory::default();
    session.append("objective".into());
    session.append(format!("you: done {}", "x".repeat(1900)));
    session.append("interrupted".into());
    assert_eq!(
        session.append("界".repeat(200)),
        Some(EpochRotationReason::Compaction)
    );
    assert_eq!(&session.recent_lines()[..2], ["objective", "you: done"]);
}

#[test]
fn only_one_editor_can_commit_the_same_revision() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    std::thread::scope(|scope| {
        let left = scope.spawn(|| store.replace(revision, "left"));
        let right = scope.spawn(|| store.replace(revision, "right"));
        let results = [left.join().unwrap(), right.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        assert!(store.load().unwrap() == winner);
    });
}

#[cfg(unix)]
#[test]
fn external_memory_must_still_be_private_and_safe_to_load() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    store.replace(revision, "private").unwrap();
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.load().is_err());
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    for text in ["token: ghp_example".to_string(), "a".repeat(1501)] {
        std::fs::write(store.path(), text).unwrap();
        assert!(store.load().is_err());
    }
}

#[test]
fn cache_hints_are_opt_in_and_keep_provider_settings_separate() {
    use fountaindive::{config::ProviderCacheConfig, models::brain::history::CacheHint};
    assert!(ProviderCacheConfig::default().hints().is_empty());
    let cache = ProviderCacheConfig {
        prompt_cache_key: Some("project".into()),
        anthropic_breakpoint: Some(true),
        gemini_prefix: Some(true),
        ..Default::default()
    };
    assert_eq!(
        cache.hints(),
        [
            CacheHint::OpenAiPromptCache {
                key: "project".into()
            },
            CacheHint::AnthropicBreakpoint,
            CacheHint::GeminiPrefix,
        ]
    );
}
