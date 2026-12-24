use chrono::NaiveDate;
use snail_core::quickadd::{Mode, QuickAdd, parse};

/// The parse in the corpus's own words: `<title> | <field=value ...>`.
fn describe(parsed: &QuickAdd) -> Vec<String> {
    let mut fields = Vec::new();
    if let Some(date) = parsed.date {
        fields.push(format!("date={date}"));
    }
    if let Some(minute) = parsed.minute {
        fields.push(format!("time={:02}:{:02}", minute / 60, minute % 60));
    }
    if let Some(minutes) = parsed.duration_minutes {
        fields.push(format!("dur={minutes}"));
    }
    if let Some(date) = parsed.deadline {
        fields.push(format!("deadline={date}"));
    }
    if let Some(repeat) = &parsed.repeat {
        fields.push(format!("repeat={}", repeat.rrule));
        if repeat.from_completion {
            fields.push("start=completion".into());
        }
    }
    if let Some(project) = &parsed.project {
        fields.push(format!("project={project}"));
    }
    fields.extend(parsed.labels.iter().map(|label| format!("label={label}")));
    if let Some(level) = parsed.priority {
        fields.push(format!("p={level}"));
    }
    if let Some(place) = &parsed.location {
        fields.push(format!("at={}", place.replace(' ', "_")));
    }
    fields.sort();
    fields
}

#[test]
fn every_phrase_parses_as_the_corpus_says() {
    let corpus = include_str!("../fixtures/quick-add.txt");
    let mut today = None;
    let mut mode = Mode::Reminder;
    let mut checked = 0;
    let mut wrong = Vec::new();
    for (number, line) in corpus.lines().enumerate() {
        if line.is_empty() || line.starts_with("# ") || line == "#" {
            continue;
        }
        if let Some(date) = line.strip_prefix("@today ") {
            today = Some(date.parse::<NaiveDate>().unwrap());
            continue;
        }
        if let Some(name) = line.strip_prefix("@mode ") {
            mode = match name {
                "event" => Mode::Event,
                "reminder" => Mode::Reminder,
                _ => panic!("line {}: unknown mode {name}", number + 1),
            };
            continue;
        }
        let (phrase, expected) = line
            .split_once(" =>")
            .unwrap_or_else(|| panic!("line {}: no =>", number + 1));
        let phrase = phrase.replace("\\t", "\t").replace("\\u00a0", "\u{a0}");
        let (title, fields) = expected.split_once(" | ").unwrap_or((expected, ""));
        let mut fields: Vec<String> = fields.split_whitespace().map(str::to_string).collect();
        fields.sort();
        let parsed = parse(&phrase, today.expect("@today comes first"), mode, &[]);
        let found = describe(&parsed);
        if parsed.title != title.trim() || found != fields {
            wrong.push(format!(
                "line {}: {phrase:?}\n  expected {:?} {fields:?}\n  found    {:?} {found:?}",
                number + 1,
                title.trim(),
                parsed.title
            ));
        }
        // Highlights are drawn from these: in order, apart, and on character boundaries.
        let mut end = 0;
        for span in &parsed.spans {
            assert!(span.range.start >= end, "{phrase:?}: spans overlap");
            assert!(phrase.get(span.range.clone()).is_some(), "{phrase:?}");
            end = span.range.end;
        }
        checked += 1;
    }
    assert!(checked >= 300, "only {checked} phrases were read");
    assert!(
        wrong.is_empty(),
        "{} of {checked} phrases:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
