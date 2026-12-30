//! Who may use the Remote Desktop connection (Windows' `RDP-Tcp` listener), as the
//! text of its security descriptor (SDDL). Windows normally allows this through the
//! Remote Desktop Users group, which Windows Home does not have: there NIM allows
//! each instance's account by itself.

use crate::security::validate_sid;

/// What Microsoft calls "User access" to the listener (`PermissionPreSet` 1 of
/// `Win32_TSPermissionsSetting.AddAccount`): query information (0x1), sign in (0x20),
/// send messages (0x80) and connect (0x100). No control of others' sessions.
pub const USER_ACCESS: u32 = 0x1a1;

/// `sddl` with user access for account `sid`; `None` when it has that already.
///
/// # Errors
///
/// When `sid` is not a SID or `sddl` has no access list to add it to.
pub fn allow(sddl: &str, sid: &str) -> Result<Option<String>, String> {
    if validate_sid(sid).is_none() {
        return Err(format!("{sid} is not a SID"));
    }
    let entries = access_entries(sddl)?;
    if entries
        .iter()
        .any(|(from, to)| allows(&sddl[*from..*to], sid))
    {
        return Ok(None);
    }
    let start = dacl(sddl).ok_or(NO_LIST)?.0;
    // After the last entry: Windows wants refusals first. Without entries, after the
    // list's flags, up to the next part of the descriptor.
    let at = match entries.last() {
        Some((_, to)) => *to,
        None => dacl(sddl).map_or(start, |(_, to)| to),
    };
    Ok(Some(format!(
        "{}(A;;{USER_ACCESS:#x};;;{sid}){}",
        &sddl[..at],
        &sddl[at..]
    )))
}

/// `sddl` with an owner and a group, from `like` when it has none: Windows refuses everyone
/// by a descriptor without them.
pub fn owned(sddl: &str, like: &str) -> String {
    if sddl.starts_with("O:") && sddl.contains("G:") {
        return sddl.to_owned();
    }
    let Some(list) = dacl(sddl).map(|(from, _)| from - 2) else {
        return sddl.to_owned();
    };
    let owner = dacl(like)
        .map(|(from, _)| &like[..from - 2])
        .filter(|owner| owner.starts_with("O:") && owner.contains("G:"))
        .unwrap_or("O:SYG:SY");
    format!("{owner}{}", &sddl[list..])
}

/// `sddl` without any entry for account `sid`; `None` when it has none.
///
/// # Errors
///
/// When `sddl` has no access list.
pub fn forget(sddl: &str, sid: &str) -> Result<Option<String>, String> {
    let mut left = sddl.to_owned();
    let mut found = false;
    for (from, to) in access_entries(sddl)?.into_iter().rev() {
        if names(&sddl[from..to], sid) {
            left.replace_range(from..to, "");
            found = true;
        }
    }
    Ok(found.then_some(left))
}

const NO_LIST: &str = "the Remote Desktop connection has no access list";

/// Where the access list (`D:`) is in `sddl`, after its marker and up to the next part.
fn dacl(sddl: &str) -> Option<(usize, usize)> {
    let mut depth = 0u32;
    let mut start = None;
    let bytes = sddl.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b':' if depth == 0 && i > 0 => match (bytes[i - 1], start) {
                (b'D', None) => start = Some(i + 1),
                (_, Some(from)) => return Some((from, i - 1)),
                _ => {}
            },
            _ => {}
        }
    }
    start.map(|from| (from, sddl.len()))
}

/// Where each entry of the access list is, its parentheses included.
fn access_entries(sddl: &str) -> Result<Vec<(usize, usize)>, String> {
    let (from, to) = dacl(sddl).ok_or(NO_LIST)?;
    let mut entries = Vec::new();
    let (mut depth, mut start) = (0u32, 0);
    for (i, b) in sddl.bytes().enumerate().take(to).skip(from) {
        match b {
            b'(' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    entries.push((start, i + 1));
                }
            }
            _ => {}
        }
    }
    Ok(entries)
}

/// The fields of an entry: type, flags, rights, two object types, account.
fn fields(entry: &str) -> Vec<&str> {
    entry
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split(';')
        .collect()
}

fn names(entry: &str, sid: &str) -> bool {
    fields(entry)
        .get(5)
        .is_some_and(|account| account.eq_ignore_ascii_case(sid))
}

/// Whether `entry` gives `sid` all of [`USER_ACCESS`]. Windows may write rights as
/// letters: two for each.
fn allows(entry: &str, sid: &str) -> bool {
    let fields = fields(entry);
    names(entry, sid)
        && fields.first() == Some(&"A")
        && fields
            .get(2)
            .and_then(|rights| mask(rights))
            .is_some_and(|mask| mask & USER_ACCESS == USER_ACCESS)
}

fn mask(rights: &str) -> Option<u32> {
    if let Some(hex) = rights.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    // The object-specific rights in the order of their bits; the others do not matter.
    const LETTERS: [&str; 9] = ["CC", "DC", "LC", "SW", "RP", "WP", "DT", "LO", "CR"];
    let mut mask = 0;
    for pair in rights.as_bytes().chunks(2) {
        if let Some(bit) = LETTERS.iter().position(|l| l.as_bytes() == pair) {
            mask |= 1 << bit;
        }
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "S-1-5-21-1-2-3-1001";
    const TWO: &str = "S-1-5-21-1-2-3-10010";
    const LISTENER: &str = "O:SYG:SYD:(A;;0xf03bf;;;SY)(A;;0xf03bf;;;BA)(A;;0x121;;;S-1-5-32-555)\
                            S:NO_ACCESS_CONTROL(AU;FA;0x1;;;WD)";

    #[test]
    fn an_account_is_allowed_once_and_forgotten() {
        let allowed = allow(LISTENER, ONE).unwrap().unwrap();
        assert_eq!(
            allowed,
            LISTENER.replace("-555)", "-555)(A;;0x1a1;;;S-1-5-21-1-2-3-1001)")
        );
        assert_eq!(allow(&allowed, ONE).unwrap(), None);
        // As Windows may write it back.
        let letters = allowed.replace("0x1a1;;;S-1-5-21", "CCWPLOCR;;;S-1-5-21");
        assert_eq!(allow(&letters, ONE).unwrap(), None);
        assert_eq!(forget(&allowed, ONE).unwrap().unwrap(), LISTENER);
        assert_eq!(forget(LISTENER, ONE).unwrap(), None);
    }

    #[test]
    fn accounts_do_not_mix() {
        let both = allow(&allow(LISTENER, ONE).unwrap().unwrap(), TWO)
            .unwrap()
            .unwrap();
        let left = forget(&both, ONE).unwrap().unwrap();
        assert_eq!(left, allow(LISTENER, TWO).unwrap().unwrap());
    }

    #[test]
    fn less_than_user_access_and_refusals_do_not_count() {
        for entry in ["(A;;0x1;;;", "(D;;0x1a1;;;"] {
            let sddl = format!("D:{entry}{ONE})");
            assert!(allow(&sddl, ONE).unwrap().is_some(), "{sddl}");
        }
    }

    #[test]
    fn a_missing_owner_is_filled_in() {
        let bare = LISTENER.replace("O:SYG:SY", "");
        assert_eq!(owned(&bare, LISTENER), LISTENER);
        assert_eq!(owned(&bare, ""), LISTENER);
        assert_eq!(owned(LISTENER, "O:BAG:BAD:"), LISTENER);
        assert_eq!(owned("no list", LISTENER), "no list");
    }

    #[test]
    fn odd_descriptors() {
        assert_eq!(
            allow("O:SYD:PS:(AU;FA;0x1;;;WD)", ONE).unwrap().unwrap(),
            format!("O:SYD:P(A;;0x1a1;;;{ONE})S:(AU;FA;0x1;;;WD)")
        );
        assert!(allow("O:SYG:SY", ONE).is_err());
        assert!(allow(LISTENER, "WD").is_err());
        assert!(forget("", ONE).is_err());
    }
}
