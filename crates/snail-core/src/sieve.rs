//! Mail filters as a Sieve script (RFC 5228, backlogv2 S7.10), so that the mail server files mail
//! while Snail is closed. One script holds an account's filters as a single if/elsif chain,
//! because the first filter to match wins.

use std::fmt::Write as _;

use crate::filters::{FilterPlace, MailFilter};

/// The name of Snail's script on the server.
pub const SCRIPT_NAME: &str = "Snail";

/// Whether [`FIND_ATTACHMENTS`] found one. The shorter `:anychild` form does not work outside a
/// loop in Dovecot 2.3.
const ATTACHED: &str = "string :is \"${attached}\" \"yes\"";
const FIND_ATTACHMENTS: &str = r#"foreverypart
{
    if header :mime :contains "Content-Disposition" "attachment" { set "attached" "yes"; }
}
"#;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    pub text: String,
    /// The filters written into it.
    pub included: usize,
    /// The filters that stay on this computer only: one the server cannot check, and those after
    /// it, which must not run before it.
    pub left_out: usize,
}

/// Server names for what filters refer to by id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    pub folders: std::collections::HashMap<i64, String>,
    pub tags: std::collections::HashMap<i64, String>,
    pub archive: Option<String>,
    pub trash: Option<String>,
}

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars().filter(|c| !c.is_control()) {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// One filter as its test and its commands, or `None` when this server cannot do it.
fn rule(
    filter: &MailFilter,
    names: &Names,
    can: &dyn Fn(&str) -> bool,
) -> Option<(String, String)> {
    let mut tests = Vec::new();
    for (headers, text) in [
        ("\"From\"", &filter.from),
        ("[\"To\", \"Cc\"]", &filter.to),
        ("\"Subject\"", &filter.subject),
        ("\"List-Id\"", &filter.list),
    ] {
        if !text.is_empty() {
            // The server would take this for a variable of its own.
            if text.contains("${") {
                return None;
            }
            tests.push(format!("header :contains {headers} {}", quote(text)));
        }
    }
    if filter.has_attachment {
        if !["foreverypart", "mime", "variables"]
            .iter()
            .all(|one| can(one))
        {
            return None;
        }
        tests.push(ATTACHED.into());
    }
    let test = match tests.as_slice() {
        [] => return None,
        [one] => one.clone(),
        many => format!("allof ({})", many.join(", ")),
    };
    let mut commands = String::new();
    let mut flags = Vec::new();
    if filter.mark_read {
        flags.push(quote("\\Seen"));
    }
    if filter.flag {
        flags.push(quote("\\Flagged"));
    }
    if let Some(tag) = filter.tag {
        flags.push(quote(names.tags.get(&tag)?));
    }
    if !flags.is_empty() {
        if !can("imap4flags") {
            return None;
        }
        let _ = writeln!(commands, "    addflag [{}];", flags.join(", "));
    }
    let folder = match filter.place {
        FilterPlace::Stay => None,
        FilterPlace::Folder(id) => Some(names.folders.get(&id)?),
        FilterPlace::Archive => Some(names.archive.as_ref()?),
        FilterPlace::Trash => Some(names.trash.as_ref()?),
        FilterPlace::MissingFolder => return None,
    };
    match folder {
        Some(folder) if can("fileinto") => {
            let _ = writeln!(commands, "    fileinto {};", quote(folder));
        }
        Some(_) => return None,
        None => commands.push_str("    keep;\n"),
    }
    Some((test, commands))
}

/// Write the script for the filters that are on, in order. `can` says which Sieve extensions the
/// server has.
pub fn script(filters: &[MailFilter], names: &Names, can: impl Fn(&str) -> bool) -> Script {
    // A filter whose folder is gone does nothing here either.
    let on: Vec<_> = filters
        .iter()
        .filter(|filter| filter.enabled && filter.place != FilterPlace::MissingFolder)
        .collect();
    let rules: Vec<_> = on
        .iter()
        .map_while(|filter| rule(filter, names, &can))
        .collect();
    let body = rules
        .iter()
        .enumerate()
        .map(|(index, (test, commands))| {
            let word = if index == 0 { "if" } else { "elsif" };
            format!("{word} {test}\n{{\n{commands}}}\n")
        })
        .collect::<String>();
    let mut needed = Vec::new();
    for (extension, mark) in [
        ("fileinto", "    fileinto "),
        ("imap4flags", "    addflag "),
        ("foreverypart", ATTACHED),
        ("mime", ATTACHED),
        ("variables", ATTACHED),
    ] {
        if rules
            .iter()
            .any(|(test, commands)| commands.contains(mark) || test.contains(mark))
        {
            needed.push(quote(extension));
        }
    }
    let mut text =
        String::from("# Written by Snail from its mail filters. Changes made here are replaced.\n");
    if !needed.is_empty() {
        let _ = writeln!(text, "require [{}];", needed.join(", "));
    }
    if body.contains(ATTACHED) {
        text.push_str(FIND_ATTACHMENTS);
    }
    text.push_str(&body);
    Script {
        text: text.replace('\n', "\r\n"),
        included: rules.len(),
        left_out: on.len() - rules.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> MailFilter {
        MailFilter {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn filters_become_one_chain_in_order() {
        let names = Names {
            folders: [(3, "Work/Bücher \"x\"".to_string())].into(),
            tags: [(4, "$label1".to_string())].into(),
            ..Default::default()
        };
        let filters = [
            MailFilter {
                from: "shop\\one".into(),
                subject: "sale".into(),
                place: FilterPlace::Folder(3),
                mark_read: true,
                tag: Some(4),
                ..filter()
            },
            MailFilter {
                enabled: false,
                from: "off".into(),
                flag: true,
                ..filter()
            },
            MailFilter {
                to: "team@".into(),
                quiet: true,
                ..filter()
            },
        ];
        let made = script(&filters, &names, |_| true);
        assert_eq!((made.included, made.left_out), (2, 0));
        assert_eq!(
            made.text.replace("\r\n", "\n"),
            r#"# Written by Snail from its mail filters. Changes made here are replaced.
require ["fileinto", "imap4flags"];
if allof (header :contains "From" "shop\\one", header :contains "Subject" "sale")
{
    addflag ["\\Seen", "$label1"];
    fileinto "Work/Bücher \"x\"";
}
elsif header :contains ["To", "Cc"] "team@"
{
    keep;
}
"#
        );
    }

    #[test]
    fn attachments_are_looked_for_before_the_chain() {
        let attachment = MailFilter {
            has_attachment: true,
            from: "a".into(),
            flag: true,
            ..filter()
        };
        let text = script(&[attachment], &Names::default(), |_| true).text;
        assert_eq!(
            text.replace("\r\n", "\n"),
            r#"# Written by Snail from its mail filters. Changes made here are replaced.
require ["imap4flags", "foreverypart", "mime", "variables"];
foreverypart
{
    if header :mime :contains "Content-Disposition" "attachment" { set "attached" "yes"; }
}
if allof (header :contains "From" "a", string :is "${attached}" "yes")
{
    addflag ["\\Flagged"];
    keep;
}
"#
        );
    }

    #[test]
    fn nothing_runs_ahead_of_a_filter_the_server_cannot_do() {
        let attachment = MailFilter {
            has_attachment: true,
            flag: true,
            ..filter()
        };
        let later = MailFilter {
            from: "a".into(),
            flag: true,
            ..filter()
        };
        let made = script(
            &[attachment.clone(), later.clone()],
            &Names::default(),
            |name| name != "mime",
        );
        assert_eq!((made.included, made.left_out), (0, 2));
        let made = script(&[later, attachment], &Names::default(), |name| {
            name != "mime"
        });
        assert_eq!((made.included, made.left_out), (1, 1));
        assert!(!made.text.contains("mime"));
        let variable = MailFilter {
            subject: "${attached}".into(),
            flag: true,
            ..filter()
        };
        assert_eq!(script(&[variable], &Names::default(), |_| true).left_out, 1);
        // No Trash folder is known.
        let trash = MailFilter {
            from: "a".into(),
            place: FilterPlace::Trash,
            ..filter()
        };
        assert_eq!(script(&[trash], &Names::default(), |_| true).left_out, 1);
    }
}
