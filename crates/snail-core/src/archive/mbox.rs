//! Reading mbox files (backlogv2 S6.2): the other half of [`super::export`]. Reads one message at
//! a time, so a file of many gigabytes needs no more memory than its largest message.

use std::io::BufRead;

use anyhow::Result;

/// Longer than any mail server accepts. The rest of such a message is skipped.
const LARGEST: usize = 256 * 1024 * 1024;

/// One message as the file has it, with CRLF line ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MboxMessage {
    pub raw: Vec<u8>,
    /// Whether the program that wrote the file says so; `None` when it says nothing.
    pub read: Option<bool>,
    pub starred: bool,
    pub tags: Vec<String>,
    /// Deleted in Thunderbird and waiting for the folder to be compacted.
    pub deleted: bool,
}

pub struct MboxReader<R> {
    input: R,
    line: Vec<u8>,
    /// `line` is the next message's separator, already read.
    ahead: bool,
    /// The input is one message, so no line separates or is quoted.
    single: bool,
}

/// `From somebody Thu Nov 27 14:03:00 2025`. A sentence that starts with “From” has no time.
fn is_separator(line: &[u8]) -> bool {
    line.starts_with(b"From ")
        && line.windows(5).any(|part| {
            part[2] == b':'
                && [0, 1, 3, 4]
                    .iter()
                    .all(|index| part[*index].is_ascii_digit() || part[*index] == b' ')
        })
}

/// Whether a file that starts like this is an mbox.
pub fn looks_like_mbox(start: &[u8]) -> bool {
    start
        .split(|byte| *byte == b'\n')
        .next()
        .is_some_and(is_separator)
}

impl<R: BufRead> MboxReader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
            ahead: false,
            single: false,
        }
    }

    fn read_line(&mut self) -> Result<bool> {
        self.line.clear();
        if self.input.read_until(b'\n', &mut self.line)? == 0 {
            return Ok(false);
        }
        while self.line.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
            self.line.pop();
        }
        Ok(true)
    }

    fn next_message(&mut self) -> Result<Option<MboxMessage>> {
        while !self.ahead {
            if !self.read_line()? {
                return Ok(None);
            }
            self.ahead = is_separator(&self.line);
        }
        self.ahead = false;
        let mut message = MboxMessage::default();
        let mut headers = true;
        // An empty line that is part of the message only if more of it follows.
        let mut blank = false;
        let mut after_empty = false;
        while self.read_line()? {
            if !self.single && after_empty && is_separator(&self.line) {
                self.ahead = true;
                break;
            }
            if blank && message.raw.len() < LARGEST {
                message.raw.extend_from_slice(b"\r\n");
            }
            blank = self.line.is_empty();
            after_empty = blank;
            if headers && blank {
                headers = false;
                message.raw.extend_from_slice(b"\r\n");
                blank = false;
                continue;
            }
            if blank || headers && message.note(&self.line) || message.raw.len() >= LARGEST {
                continue;
            }
            let quotes = self.line.iter().take_while(|byte| **byte == b'>').count();
            let quoted = !self.single && quotes > 0 && self.line[quotes..].starts_with(b"From ");
            message
                .raw
                .extend_from_slice(&self.line[usize::from(quoted)..]);
            message.raw.extend_from_slice(b"\r\n");
        }
        Ok(Some(message))
    }
}

impl MboxReader<&[u8]> {
    /// A file that holds one message and no separator, such as one of Maildir's.
    pub fn whole(raw: &[u8]) -> Result<MboxMessage> {
        let mut reader = MboxReader::new(raw);
        reader.ahead = true;
        reader.single = true;
        Ok(reader.next_message()?.unwrap_or_default())
    }
}

impl MboxMessage {
    /// Take in a header that a mail program added for itself. Returns whether to leave it out.
    fn note(&mut self, line: &[u8]) -> bool {
        let line = String::from_utf8_lossy(line);
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "x-mozilla-status" => {
                let flags = u32::from_str_radix(value, 16).unwrap_or(0);
                self.read = Some(flags & 1 != 0);
                self.starred |= flags & 4 != 0;
                self.deleted = flags & 8 != 0;
            }
            "x-mozilla-status2" => {}
            "x-mozilla-keys" => self.tags = value.split_whitespace().map(str::to_owned).collect(),
            // Alpine, mutt and Dovecot.
            "status" => self.read = Some(value.contains('R')),
            "x-status" => {
                self.starred |= value.contains('F');
                self.deleted |= value.contains('D');
            }
            _ => return false,
        }
        true
    }
}

impl<R: BufRead> Iterator for MboxReader<R> {
    type Item = Result<MboxMessage>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_message().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<MboxMessage> {
        MboxReader::new(text.as_bytes())
            .collect::<Result<_>>()
            .unwrap()
    }

    #[test]
    fn thunderbirds_flags_and_tags_are_read_and_left_out_of_the_message() {
        let found = read(
            "From - Thu Nov 27 14:03:00 2025\nX-Mozilla-Status: 0005\nX-Mozilla-Status2: 00000000\n\
             X-Mozilla-Keys: $label1 trip                          \nSubject: One\n\nHello\n\n\
             From a sentence in the text.\n>From here on\n\n\
             From - Thu Nov 27 15:03:00 2025\nX-Mozilla-Status: 0008\nSubject: Two\n\nGone\n",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(
            String::from_utf8_lossy(&found[0].raw),
            "Subject: One\r\n\r\nHello\r\n\r\nFrom a sentence in the text.\r\nFrom here on\r\n"
        );
        assert_eq!((found[0].read, found[0].starred), (Some(true), true));
        assert_eq!(found[0].tags, ["$label1", "trip"]);
        assert!(found[1].deleted && !found[0].deleted);
    }

    #[test]
    fn what_snail_exports_comes_back_unchanged() {
        let messages: [&[u8]; 3] = [
            b"Subject: A\r\n\r\nFrom me\r\n>From you\r\n\r\nFrom noon to 12:30 we eat\r\n",
            b"Subject: Empty\r\n\r\n",
            b"Subject: B\r\n\r\ntwo\r\n\r\n\r\nblank lines\r\n",
        ];
        let mut file = Vec::new();
        for message in messages {
            super::super::export::write_mbox_message(&mut file, Some("a@b.test"), Some(9), message)
                .unwrap();
        }
        let found: Vec<_> = MboxReader::new(&file[..]).map(|m| m.unwrap().raw).collect();
        assert_eq!(found, messages);
    }
}
