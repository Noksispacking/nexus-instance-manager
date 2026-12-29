//! Instance names, account names and passwords.

use crate::old_names;

/// Start of the Windows account names of instances.
pub const ACCOUNT_PREFIX: &str = "nim-";
/// Windows local account names are limited to 20 characters; the
/// longer of the two prefixes in use uses 5.
pub const MAX_NAME_LEN: usize = 15;
/// How long a generated password is.
pub const PASSWORD_LEN: usize = 24;
/// The shortest and longest password a person may choose, in characters.
pub const MIN_PASSWORD_CHARS: usize = 8;
pub const MAX_PASSWORD_CHARS: usize = 64;
/// In the error for a password Windows itself refuses (this PC's password policy).
pub const PASSWORD_POLICY: &str = "password policy";

/// Every instance connects to the local Remote Desktop service through this address,
/// on the port the listener is configured with.
pub const RDP_HOST: &str = "127.0.0.2";

const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGITS: &[u8] = b"23456789";
const SYMBOLS: &[u8] = b"!#$%&*+-=?@^_";

/// Instance names: 1 to 15 characters, lowercase letters, digits and hyphens,
/// starting with a letter and not ending with a hyphen.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(format!("use 1 to {MAX_NAME_LEN} characters"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("use lowercase letters, digits and hyphens only".into());
    }
    if !name.as_bytes()[0].is_ascii_lowercase() {
        return Err("start with a letter".into());
    }
    if name.ends_with('-') {
        return Err("don't end with a hyphen".into());
    }
    Ok(())
}

/// Passwords a person chooses for an instance's account: 8 to 64 characters, no
/// control characters, and no space at either end (easy to miss when it is read
/// or copied). This PC's password policy may ask for more; Windows checks that
/// when the password is set.
pub fn validate_password(password: &str) -> Result<(), String> {
    let length = password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&length) {
        return Err(format!(
            "use {MIN_PASSWORD_CHARS} to {MAX_PASSWORD_CHARS} characters"
        ));
    }
    if password.chars().any(char::is_control) {
        return Err("don't use tabs, line breaks or other control characters".into());
    }
    if password.trim() != password {
        return Err("don't start or end with a space".into());
    }
    Ok(())
}

pub fn account_name(name: &str) -> String {
    format!("{ACCOUNT_PREFIX}{name}")
}

/// `account` without the prefix of an instance account, of this version or of the
/// ones before the names changed; `None` for any other account.
pub fn strip_account_prefix(account: &str) -> Option<&str> {
    [ACCOUNT_PREFIX, old_names::ACCOUNT_PREFIX]
        .into_iter()
        .find_map(|prefix| {
            account
                .get(..prefix.len())
                .filter(|start| start.eq_ignore_ascii_case(prefix))
                .map(|_| &account[prefix.len()..])
        })
}

/// Whether `account` is the Windows account NIM made for the instance `name`.
pub fn is_account_of(account: &str, name: &str) -> bool {
    strip_account_prefix(account).is_some_and(|rest| rest.eq_ignore_ascii_case(name))
}

/// The instance an account belongs to, if it is a NIM account. Windows may report
/// the name in any case.
pub fn instance_from_account(account: &str) -> Option<String> {
    let name = strip_account_prefix(account)?.to_ascii_lowercase();
    validate_name(&name).ok().map(|()| name)
}

/// Picks a uniformly random index below `len` from a byte source (rejection sampling).
fn pick(len: usize, next: &mut impl FnMut() -> u8) -> usize {
    let limit = 256 - 256 % len;
    loop {
        let byte = next() as usize;
        if byte < limit {
            return byte % len;
        }
    }
}

/// Builds a password with at least one character from each class, from a source of
/// cryptographically random bytes.
pub fn generate_password(mut next: impl FnMut() -> u8) -> String {
    let all: Vec<u8> = [LOWER, UPPER, DIGITS, SYMBOLS].concat();
    let mut chars: Vec<u8> = [LOWER, UPPER, DIGITS, SYMBOLS]
        .iter()
        .map(|class| class[pick(class.len(), &mut next)])
        .collect();
    while chars.len() < PASSWORD_LEN {
        chars.push(all[pick(all.len(), &mut next)]);
    }
    for i in (1..chars.len()).rev() {
        let j = pick(i + 1, &mut next);
        chars.swap(i, j);
    }
    String::from_utf8(chars).expect("password alphabet is ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_good_names() {
        for name in ["a", "demo-1", "alt7", "abcdefghijklmno"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn rejects_bad_names() {
        for name in [
            "",
            "1abc",
            "Abc",
            "a_b",
            "a b",
            "abc-",
            "abcdefghijklmnop",
            "ä",
        ] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn account_names_fit_windows_limit() {
        assert_eq!(account_name("demo-1"), "nim-demo-1");
        assert!(account_name(&"a".repeat(MAX_NAME_LEN)).len() <= 20);
    }

    #[test]
    fn passwords_have_every_class() {
        let mut state = 7u32;
        for _ in 0..200 {
            let password = generate_password(|| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            });
            assert_eq!(password.len(), PASSWORD_LEN);
            for class in [LOWER, UPPER, DIGITS, SYMBOLS] {
                assert!(password.bytes().any(|b| class.contains(&b)), "{password}");
            }
        }
    }

    #[test]
    fn chosen_passwords_are_checked() {
        for good in ["12345678", "correct horse", "pässwörter", &"a".repeat(64)] {
            assert!(validate_password(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "1234567",
            " leading1",
            "trailing1 ",
            "tab\tinside",
            &"a".repeat(65),
        ] {
            assert!(validate_password(bad).is_err(), "{bad:?}");
        }
        assert!(validate_password(&generate_password(|| 3)).is_ok());
    }

    #[test]
    fn rejection_sampling_skips_biased_bytes() {
        let mut bytes = [255u8, 254, 3].into_iter();
        assert_eq!(pick(10, &mut || bytes.next().unwrap()), 3);
    }

    #[test]
    fn finds_the_instance_of_an_account() {
        assert_eq!(
            instance_from_account("nim-demo-1").as_deref(),
            Some("demo-1")
        );
        assert_eq!(
            instance_from_account("NIM-DEMO-1").as_deref(),
            Some("demo-1")
        );
        assert_eq!(instance_from_account("Someone"), None);
        assert_eq!(instance_from_account("nim-"), None);
        assert_eq!(instance_from_account("ni"), None);
        let old = format!("{}demo-1", old_names::ACCOUNT_PREFIX);
        assert_eq!(instance_from_account(&old).as_deref(), Some("demo-1"));
        assert!(is_account_of(&old, "demo-1"));
        assert!(is_account_of("NIM-demo-1", "demo-1"));
        assert!(!is_account_of("NIM-demo-1", "demo-2"));
        assert!(!is_account_of("demo-1", "demo-1"));
        assert_eq!(instance_from_account("nim-bad_name"), None);
    }
}
