//! OPML import and export (R2.3).
//!
//! Folders are one level deep, as in NetNewsWire: an outline inside a folder inside a folder is
//! filed under the outermost folder, so nothing is lost on import.

use anyhow::{Result, anyhow};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, Event};

/// One subscription in an OPML file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpmlFeed {
    pub title: Option<String>,
    pub xml_url: String,
    pub html_url: Option<String>,
    pub folder: Option<String>,
}

/// Read every feed in an OPML document.
pub fn parse(bytes: &[u8]) -> Result<Vec<OpmlFeed>> {
    let mut reader = quick_xml::Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut feeds = Vec::new();
    // The folder title at each open outline level (`None` for an outline that is a feed).
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut saw_opml = false;
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| anyhow!("not an OPML file: {error}"))?;
        match event {
            Event::Start(element) | Event::Empty(element)
                if element.local_name().as_ref().eq_ignore_ascii_case(b"opml") =>
            {
                saw_opml = true;
            }
            Event::Start(ref element) | Event::Empty(ref element)
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                let is_empty = matches!(event, Event::Empty(_));
                let mut title = None;
                let mut text = None;
                let mut xml_url = None;
                let mut html_url = None;
                for attribute in element.attributes().flatten() {
                    let key = String::from_utf8_lossy(attribute.key.local_name().as_ref())
                        .to_ascii_lowercase();
                    let value = attribute
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map(|value| value.trim().to_string())
                        .unwrap_or_default();
                    if value.is_empty() {
                        continue;
                    }
                    match key.as_str() {
                        "title" => title = Some(value),
                        "text" => text = Some(value),
                        "xmlurl" => xml_url = Some(value),
                        "htmlurl" => html_url = Some(value),
                        _ => {}
                    }
                }
                let name = title.or(text);
                match xml_url {
                    Some(xml_url) => {
                        let folder = stack.iter().flatten().next().cloned();
                        if !feeds.iter().any(|feed: &OpmlFeed| feed.xml_url == xml_url) {
                            feeds.push(OpmlFeed {
                                title: name,
                                xml_url,
                                html_url,
                                folder,
                            });
                        }
                        if !is_empty {
                            stack.push(None);
                        }
                    }
                    None if !is_empty => stack.push(name),
                    None => {}
                }
            }
            Event::End(element)
                if element
                    .local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if !saw_opml {
        return Err(anyhow!("not an OPML file"));
    }
    Ok(feeds)
}

/// Write feeds as OPML 2.0, grouped by folder (feeds without one first).
pub fn write(title: &str, feeds: &[OpmlFeed]) -> String {
    let mut writer = quick_xml::Writer::new_with_indent(Vec::new(), b' ', 2);
    let _ = writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)));
    let mut opml = BytesStart::new("opml");
    opml.push_attribute(("version", "2.0"));
    let _ = writer.write_event(Event::Start(opml));
    let _ = writer.write_event(Event::Start(BytesStart::new("head")));
    let _ = writer
        .create_element("title")
        .write_text_content(quick_xml::events::BytesText::new(title));
    let _ = writer.write_event(Event::End(BytesEnd::new("head")));
    let _ = writer.write_event(Event::Start(BytesStart::new("body")));

    let mut folders: Vec<&str> = Vec::new();
    for feed in feeds {
        if let Some(folder) = feed.folder.as_deref()
            && !folders.contains(&folder)
        {
            folders.push(folder);
        }
    }
    let outline = |feed: &OpmlFeed| {
        let mut element = BytesStart::new("outline");
        let name = feed.title.as_deref().unwrap_or(&feed.xml_url);
        element.push_attribute(("type", "rss"));
        element.push_attribute(("text", name));
        element.push_attribute(("title", name));
        element.push_attribute(("xmlUrl", feed.xml_url.as_str()));
        if let Some(html) = &feed.html_url {
            element.push_attribute(("htmlUrl", html.as_str()));
        }
        element
    };
    for feed in feeds.iter().filter(|feed| feed.folder.is_none()) {
        let _ = writer.write_event(Event::Empty(outline(feed)));
    }
    for folder in folders {
        let mut element = BytesStart::new("outline");
        element.push_attribute(("text", folder));
        element.push_attribute(("title", folder));
        let _ = writer.write_event(Event::Start(element));
        for feed in feeds
            .iter()
            .filter(|feed| feed.folder.as_deref() == Some(folder))
        {
            let _ = writer.write_event(Event::Empty(outline(feed)));
        }
        let _ = writer.write_event(Event::End(BytesEnd::new("outline")));
    }
    let _ = writer.write_event(Event::End(BytesEnd::new("body")));
    let _ = writer.write_event(Event::End(BytesEnd::new("opml")));
    let mut text = String::from_utf8(writer.into_inner()).unwrap_or_default();
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETNEWSWIRE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="1.1">
<head><title>Subscriptions-OnMyMac.opml</title></head>
<body>
<outline text="Daring Fireball" title="Daring Fireball" type="rss" version="RSS" htmlUrl="https://daringfireball.net/" xmlUrl="https://daringfireball.net/feeds/main"/>
<outline text="Tech" title="Tech">
  <outline text="Ars &amp; Co" title="Ars &amp; Co" type="rss" xmlUrl="https://feeds.arstechnica.com/arstechnica/index"/>
  <outline text="Deeper">
    <outline text="Nested" type="rss" xmlUrl="https://nested.test/feed"/>
  </outline>
  <outline text="Dup" type="rss" xmlUrl="https://daringfireball.net/feeds/main"/>
</outline>
<outline text="Empty folder"></outline>
</body>
</opml>"#;

    #[test]
    fn a_netnewswire_export_imports_with_its_folders() {
        let feeds = parse(NETNEWSWIRE.as_bytes()).unwrap();
        assert_eq!(feeds.len(), 3, "the duplicate is skipped");
        assert_eq!(feeds[0].folder, None);
        assert_eq!(
            feeds[0].html_url.as_deref(),
            Some("https://daringfireball.net/")
        );
        assert_eq!(feeds[1].title.as_deref(), Some("Ars & Co"));
        assert_eq!(feeds[1].folder.as_deref(), Some("Tech"));
        assert_eq!(
            feeds[2].folder.as_deref(),
            Some("Tech"),
            "flattened to one level"
        );
    }

    #[test]
    fn export_round_trips() {
        let feeds = parse(NETNEWSWIRE.as_bytes()).unwrap();
        let written = write("Snail feeds", &feeds);
        assert!(written.contains("xmlUrl=\"https://feeds.arstechnica.com/arstechnica/index\""));
        assert!(written.contains("Ars &amp; Co"));
        assert_eq!(parse(written.as_bytes()).unwrap(), feeds);
    }

    #[test]
    fn non_opml_is_rejected() {
        assert!(parse(b"<rss version=\"2.0\"></rss>").is_err());
        assert!(parse(b"garbage <<<").is_err());
    }
}
