//! Provider-neutral reminder fields and one-time import plans (backlog-calendar C6).

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::reminders::{Due, Repeat};

pub mod google;
pub mod todoist;
pub mod vtodo;

/// Fields present in at least one sync provider. Provider projections must not overwrite the
/// other fields in the SQLite reminder, even when the server sends null or omits a property.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFields {
    pub title: String,
    pub notes: Option<String>,
    pub due: Option<Due>,
    pub start: Option<Due>,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub repeat: Option<Repeat>,
    pub alerts: Vec<i64>,
    pub absolute_alerts: Vec<i64>,
    pub completed_at: Option<i64>,
    /// UID for VTODO or task ID for Google Tasks.
    pub parent: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderKind {
    CalDav,
    Google,
}

impl ProviderKind {
    pub fn local_fields(self) -> &'static str {
        match self {
            Self::CalDav => {
                "Sections, durations, deadlines, repeat from completion, and links to mail or events stay in Snail. Task dates are stored to the minute."
            }
            Self::Google => {
                "Due times and time zones, start times, sections, priorities, labels, durations, deadlines, recurrence, alerts, and links to mail or events stay in Snail."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskList {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTask {
    pub id: String,
    pub uid: String,
    pub etag: Option<String>,
    pub fields: TaskFields,
    /// Raw CalDAV resource, if available. Unsupported properties can be left untouched.
    pub raw: Option<String>,
    /// An assigned Google task cannot be inserted, moved, or deleted by this client.
    pub read_only: bool,
}

/// Implementations return a complete, authoritative snapshot or an error (never a partial page).
pub trait TaskProvider {
    fn kind(&self) -> ProviderKind;
    fn lists(&self) -> Result<Vec<TaskList>>;
    fn tasks(&self, list: &str) -> Result<Vec<RemoteTask>>;
    fn save(
        &self,
        list: &str,
        uid: &str,
        fields: &TaskFields,
        current: Option<&RemoteTask>,
    ) -> Result<RemoteTask>;
    fn delete(&self, list: &str, current: &RemoteTask) -> Result<()>;
}

#[derive(Debug, Default)]
pub struct ImportPlan {
    pub projects: Vec<ImportProject>,
    pub skipped: usize,
    pub unparsed_dates: usize,
}

#[derive(Debug, Default)]
pub struct ImportProject {
    pub key: String,
    pub name: String,
    pub inbox: bool,
    pub sections: Vec<String>,
    pub tasks: Vec<ImportTask>,
}

#[derive(Debug, Default)]
pub struct ImportTask {
    pub key: String,
    /// Parent source key (which may differ from the wire ID contained in fields).
    pub parent: Option<String>,
    pub section: Option<String>,
    pub fields: TaskFields,
}

pub const MAX_IMPORT_BYTES: usize = 16 * 1024 * 1024;

#[cfg(test)]
pub(crate) mod wire {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    pub fn bind() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (listener, base)
    }

    pub struct Request {
        pub first: String,
        pub headers: Vec<String>,
        pub body: String,
        stream: TcpStream,
    }

    impl Request {
        pub fn next(listener: &TcpListener) -> Self {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                let line = header.trim_end().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("content-length: ") {
                    length = value.parse::<usize>().unwrap();
                }
                headers.push(line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            Self {
                first: first.trim_end().into(),
                headers,
                body: String::from_utf8(body).unwrap(),
                stream,
            }
        }

        pub fn respond(mut self, status: &str, headers: &str, body: &str) {
            write!(self.stream,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",body.len()).unwrap();
        }
    }
}
