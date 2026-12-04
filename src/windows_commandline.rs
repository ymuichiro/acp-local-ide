//! Bounded Windows CRT-style argument quoting for a future direct native
//! process launcher. This is not a shell command and is not yet used to start
//! an agent. Programs that implement their own parser can behave differently.

use anyhow::{Result, bail, ensure};

const MAX_WIDE_WITH_NUL: usize = 32_767;
const QUOTE: u16 = b'"' as u16;
const SLASH: u16 = b'\\' as u16;
const SPACE: u16 = b' ' as u16;

fn push(output: &mut Vec<u16>, value: u16) -> Result<()> {
    ensure!(
        output.len() < MAX_WIDE_WITH_NUL - 1,
        "Windows command line exceeds limit"
    );
    output.push(value);
    Ok(())
}

fn slash_run(output: &mut Vec<u16>, count: usize) -> Result<()> {
    ensure!(
        count <= MAX_WIDE_WITH_NUL - 1 - output.len(),
        "Windows command line exceeds limit"
    );
    output.extend(std::iter::repeat_n(SLASH, count));
    Ok(())
}

fn append_argument(output: &mut Vec<u16>, argument: &[u16]) -> Result<()> {
    ensure!(argument.len() < MAX_WIDE_WITH_NUL, "argument is too long");
    ensure!(!argument.contains(&0), "argument contains NUL");
    push(output, QUOTE)?;
    let mut pending_slashes = 0usize;
    for &unit in argument {
        match unit {
            SLASH => pending_slashes += 1,
            QUOTE => {
                slash_run(
                    output,
                    pending_slashes
                        .checked_mul(2)
                        .and_then(|v| v.checked_add(1))
                        .ok_or_else(|| anyhow::anyhow!("argument is too long"))?,
                )?;
                push(output, QUOTE)?;
                pending_slashes = 0;
            }
            _ => {
                slash_run(output, pending_slashes)?;
                push(output, unit)?;
                pending_slashes = 0;
            }
        }
    }
    slash_run(
        output,
        pending_slashes
            .checked_mul(2)
            .ok_or_else(|| anyhow::anyhow!("argument is too long"))?,
    )?;
    push(output, QUOTE)
}

/// Construct a writable, NUL-terminated UTF-16 command line. The caller must
/// independently provide the verified absolute executable as lpApplicationName
/// and must never use this for cmd.exe, batch files, or a shell. The program
/// name is quoted separately because CRT parsing treats argv[0] specially.
pub fn build(program: &[u16], arguments: &[&[u16]]) -> Result<Vec<u16>> {
    if program.is_empty()
        || program.len() >= MAX_WIDE_WITH_NUL
        || program.contains(&0)
        || program.contains(&QUOTE)
    {
        bail!("invalid Windows program name");
    }
    let mut result = Vec::new();
    push(&mut result, QUOTE)?;
    for &unit in program {
        push(&mut result, unit)?;
    }
    push(&mut result, QUOTE)?;
    for argument in arguments {
        push(&mut result, SPACE)?;
        append_argument(&mut result, argument)?;
    }
    result.push(0);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().collect()
    }

    // Parse the argument portion according to the documented CRT rules,
    // independently of the encoder. argv[0] is handled separately.
    fn parse_arguments(line: &[u16]) -> Vec<Vec<u16>> {
        let mut result = Vec::new();
        let mut index = 0;
        while index < line.len() {
            while index < line.len() && matches!(line[index], 0x20 | 0x09) {
                index += 1;
            }
            if index == line.len() {
                break;
            }
            let mut item = Vec::new();
            let mut quoted = false;
            while index < line.len() {
                let start = index;
                while index < line.len() && line[index] == SLASH {
                    index += 1;
                }
                let count = index - start;
                if index < line.len() && line[index] == QUOTE {
                    item.extend(std::iter::repeat_n(SLASH, count / 2));
                    if count % 2 == 1 {
                        item.push(QUOTE);
                    } else {
                        quoted = !quoted;
                    }
                    index += 1;
                } else {
                    item.extend(std::iter::repeat_n(SLASH, count));
                    if index == line.len() || (!quoted && matches!(line[index], 0x20 | 0x09)) {
                        break;
                    }
                    item.push(line[index]);
                    index += 1;
                }
            }
            result.push(item);
        }
        result
    }

    #[test]
    fn arguments_round_trip_quotes_spaces_backslashes_and_unpaired_utf16() -> Result<()> {
        let program = wide(r"C:\Program Files\Agent\agent.exe");
        let examples = [
            wide(""),
            wide("a b"),
            wide("x\ty"),
            wide(r#"a"b"#),
            wide(r#"a\"b"#),
            wide(r"C:\trailing\\"),
            wide("&|<>%"),
            vec![0xd800, b'x' as u16],
        ];
        let args = examples.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let line = build(&program, &args)?;
        assert_eq!(line.last(), Some(&0));
        assert_eq!(line[0], QUOTE);
        assert_eq!(&line[1..1 + program.len()], program);
        assert_eq!(line[program.len() + 1], QUOTE);
        assert_eq!(
            parse_arguments(&line[program.len() + 2..line.len() - 1]),
            examples
        );
        Ok(())
    }

    #[test]
    fn all_short_argument_combinations_round_trip_and_limits_fail_closed() -> Result<()> {
        let program = wide(r"C:\agent.exe");
        let alphabet = [b'a' as u16, SPACE, SLASH, QUOTE];
        let mut cases = vec![Vec::new()];
        for _ in 0..4 {
            let previous = cases.clone();
            for prefix in previous {
                for &unit in &alphabet {
                    let mut next = prefix.clone();
                    next.push(unit);
                    cases.push(next);
                }
            }
        }
        for argument in cases {
            let line = build(&program, &[&argument])?;
            assert_eq!(
                parse_arguments(&line[program.len() + 2..line.len() - 1]),
                vec![argument]
            );
        }
        assert!(build(&[], &[]).is_err());
        assert!(build(&[b'a' as u16, QUOTE], &[]).is_err());
        assert!(build(&program, &[&[b'a' as u16, 0, b'b' as u16]]).is_err());
        assert!(build(&program, &[&vec![b'x' as u16; MAX_WIDE_WITH_NUL]]).is_err());
        Ok(())
    }
}
