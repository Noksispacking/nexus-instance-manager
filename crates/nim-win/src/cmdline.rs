//! Windows command lines: how `CreateProcess` expects a program and its arguments
//! quoted, so the C runtime of the started program splits them back exactly.

/// `program` and `args` as one command line.
pub fn command_line(program: &str, args: &[String]) -> String {
    let mut line = quote(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    line
}

/// One argument, quoted when it needs to be. Backslashes are literal except
/// before a quote, where they are doubled.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_only_what_needs_it() {
        let args = [
            "--fps".to_string(),
            "2,30".into(),
            r"C:\Users\Public\nexus-instance-manager\out file.md".into(),
            String::new(),
            r#"say "hi""#.into(),
            r"trailing\".into(),
            r"space and slash\".into(),
        ];
        assert_eq!(
            command_line(
                r"C:\Users\Public\nexus-instance-manager\run\tool.exe",
                &args
            ),
            r#"C:\Users\Public\nexus-instance-manager\run\tool.exe --fps 2,30 "C:\Users\Public\nexus-instance-manager\out file.md" "" "say \"hi\"" trailing\ "space and slash\\""#
        );
    }
}
