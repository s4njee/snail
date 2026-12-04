//! Writing stored mail out in standard formats (E23.11): mbox for Thunderbird and Apple Mail,
//! and one `.eml` per message.

use std::io::Write;

use anyhow::Result;

/// The `From ` separator's sender: the address alone, or `MAILER-DAEMON` when there is none.
fn separator_sender(from: Option<&str>) -> String {
    from.map(str::trim)
        .filter(|address| !address.is_empty() && !address.contains(char::is_whitespace))
        .unwrap_or("MAILER-DAEMON")
        .to_string()
}

/// asctime, as mbox separators carry it: `Thu Nov 27 14:03:00 2025`.
fn separator_date(date: Option<i64>) -> String {
    chrono::DateTime::from_timestamp(date.unwrap_or(0), 0)
        .unwrap_or_default()
        .format("%a %b %e %H:%M:%S %Y")
        .to_string()
}

/// One message in mboxrd form: a `From ` line, the message with LF line ends and every
/// `>*From ` line quoted with one more `>`, then a blank line.
pub fn write_mbox_message(
    out: &mut impl Write,
    from: Option<&str>,
    date: Option<i64>,
    bytes: &[u8],
) -> Result<()> {
    writeln!(
        out,
        "From {} {}",
        separator_sender(from),
        separator_date(date)
    )?;
    let mut lines = bytes.split(|byte| *byte == b'\n').peekable();
    while let Some(line) = lines.next() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if lines.peek().is_none() && line.is_empty() {
            break;
        }
        let unquoted = line
            .iter()
            .position(|byte| *byte != b'>')
            .unwrap_or(line.len());
        if line[unquoted..].starts_with(b"From ") {
            out.write_all(b">")?;
        }
        out.write_all(line)?;
        out.write_all(b"\n")?;
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// A stable, sortable file name for one exported message.
pub fn eml_name(id: i64, date: Option<i64>) -> String {
    let stamp = chrono::DateTime::from_timestamp(date.unwrap_or(0), 0)
        .unwrap_or_default()
        .format("%Y%m%d-%H%M%S");
    format!("{stamp}-{id}.eml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mboxrd_quotes_from_lines_and_ends_lines_with_lf() {
        let mut out = Vec::new();
        let message = b"Subject: hi\r\n\r\nFrom here on\r\n>From quoted\r\nbye\r\n";
        write_mbox_message(
            &mut out,
            Some("a@example.com"),
            Some(1_764_547_200),
            message,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "From a@example.com Mon Dec  1 00:00:00 2025\nSubject: hi\n\n>From here on\n>>From quoted\nbye\n\n"
        );
        let mut out = Vec::new();
        write_mbox_message(&mut out, Some("Ada Lovelace"), None, b"x").unwrap();
        assert!(out.starts_with(b"From MAILER-DAEMON Thu Jan  1 00:00:00 1970\nx\n"));
    }

    #[test]
    fn eml_names_sort_by_date() {
        assert_eq!(eml_name(7, Some(1_764_547_200)), "20251201-000000-7.eml");
    }
}
