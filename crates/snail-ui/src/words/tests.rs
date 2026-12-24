use super::*;

const SAMPLE: &str = r#"
msgid ""
msgstr ""
"Language: de\n"

# A comment.
#: shell.rs
msgid "Archive"
msgstr "Archivieren"

msgid ""
"Two "
"lines\n"
msgstr "Zwei \"Zeilen\"\n"

#, fuzzy
msgid "Unsure"
msgstr "Unsicher"

msgid "Not done"
msgstr ""

msgid "{count} message"
msgid_plural "{count} messages"
msgstr[0] "{count} Nachricht"
msgstr[1] "{count} Nachrichten"
"#;

#[test]
fn a_gettext_file_is_read() {
    let catalogue = parse(SAMPLE);
    let text = |id: &str, form: usize| catalogue.get(id).and_then(|it| it[form].as_deref());
    assert_eq!(text("Archive", 0), Some("Archivieren"));
    assert_eq!(text("Two lines\n", 0), Some("Zwei \"Zeilen\"\n"));
    assert_eq!(text("{count} message", 0), Some("{count} Nachricht"));
    assert_eq!(text("{count} message", 1), Some("{count} Nachrichten"));
    assert_eq!(text("Unsure", 0), None);
    assert_eq!(text("Not done", 0), None);
    assert_eq!(text("", 0), None);
}

#[test]
fn values_go_where_their_names_are() {
    let text = "{b} then {a}, {unknown} and {";
    assert_eq!(
        fill(text, &[("a", &1), ("b", &"{a}")]),
        "{a} then 1, {unknown} and {"
    );
}

#[test]
fn a_language_is_found_by_its_tag() {
    assert_eq!(Language::from_tag("de_AT.UTF-8"), Some(Language::German));
    assert_eq!(Language::from_tag("FR-ca"), Some(Language::French));
    assert_eq!(Language::from_tag("en"), Some(Language::English));
    assert_eq!(Language::from_tag("den"), None);
    assert_eq!(Language::from_tag("C"), None);
}

/// One test for all three, because the language is the whole process's.
#[test]
fn texts_dates_and_numbers_follow_the_language() {
    let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    let read = |language| {
        set_language(language);
        let texts = (
            tr("Archive"),
            date(&day, "%A, %B %-d"),
            decimal(1234.5, 1) + &weekday_letter(Weekday::Sun) + &mailbox("Archive"),
            trn!(0, "{count} message", "{count} messages"),
            trn!(1, "{count} message", "{count} messages"),
            trn!(2, "{count} message", "{count} messages"),
        );
        set_language(Language::English);
        texts
    };
    let own = |text: &str| text.to_string();
    assert_eq!(
        read(Language::English),
        (
            "Archive",
            own("Sunday, March 1"),
            own("1234.5SArchive"),
            own("0 messages"),
            own("1 message"),
            own("2 messages")
        )
    );
    assert_eq!(
        read(Language::German),
        (
            "Archivieren",
            own("Sonntag, 1. März"),
            own("1234,5SArchiv"),
            own("0 Nachrichten"),
            own("1 Nachricht"),
            own("2 Nachrichten")
        )
    );
    assert_eq!(
        read(Language::French),
        (
            "Archiver",
            own("dimanche 1 mars"),
            own("1234,5DArchives"),
            own("0 message"),
            own("1 message"),
            own("2 messages")
        )
    );
    assert_eq!(tr("No such text"), "No such text");
}
