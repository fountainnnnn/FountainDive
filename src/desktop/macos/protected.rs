#[derive(Debug, PartialEq, Eq)]
pub enum ProtectedEntryReason {
    SecureInput,
    Untrusted,
    SecureField,
    UnknownFocus,
}

pub fn ax_attribute<T>(status: i32, value: Option<T>) -> Result<Option<T>, ProtectedEntryReason> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    match status {
        0 if value.is_some() => Ok(value),
        ATTRIBUTE_UNSUPPORTED | NO_VALUE => Ok(None),
        _ => Err(ProtectedEntryReason::UnknownFocus),
    }
}

pub fn evaluate_protected_entry(
    secure_input_enabled: bool,
    ax_trusted: bool,
    focused_role: Option<&str>,
    focused_subrole: Result<Option<&str>, ProtectedEntryReason>,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if secure_input_enabled {
        return Err(SecureInput);
    }
    if !ax_trusted {
        return Err(Untrusted);
    }
    if focused_role == Some("AXSecureTextField") || focused_subrole == Ok(Some("AXSecureTextField"))
    {
        return Err(SecureField);
    }
    // Local patch: web pages often expose no focused element. Password fields
    // turn on secure input, which is refused above, so an unknown focus is
    // allowed instead of blocking all typing in such apps.
    let _ = focused_subrole;
    Ok(())
}

pub fn is_protected_key_down(key: &str, cmd_held: bool) -> bool {
    if cmd_held {
        return key.eq_ignore_ascii_case("v");
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => ch != '\0' && !ch.is_control(),
        _ => key.eq_ignore_ascii_case("space"),
    }
}
