//! The giving side of XDND, version 5 (<https://freedesktop.org/wiki/Specifications/XDND/>).
//!
//! The usual source grabs the pointer. Here the button press belongs to GPUI's connection, whose
//! grab lasts until the button is released, so this one asks the server where the pointer is.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndAware,
        XdndProxy,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndActionCopy,
        TARGETS,
        URI_LIST: b"text/uri-list",
    }
}

const VERSION: u32 = 5;
const POLL: Duration = Duration::from_millis(15);
/// A target that has not answered by now is taken as busy, and asked again.
const ANSWER: Duration = Duration::from_millis(500);
/// How long a target may take to fetch the files' names after the drop.
const FINISH: Duration = Duration::from_secs(15);
/// Escape on every keyboard that goes through evdev.
const ESCAPE: usize = 9;

/// `text/uri-list` for some files.
fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .filter_map(|path| url::Url::from_file_path::<&Path>(path).ok())
        .flat_map(|url| format!("{url}\r\n").into_bytes())
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
struct Target {
    window: Window,
    /// Where messages go: the window itself, or its proxy.
    to: Window,
    version: u32,
}

struct Source {
    connection: RustConnection,
    atoms: Atoms,
    root: Window,
    window: Window,
    uris: Vec<u8>,
    target: Option<Target>,
    accepted: bool,
    asked: Option<Instant>,
    finished: bool,
}

/// Follow the pointer, from outside `origin` until the button is released, and drop there.
pub fn run(paths: &[PathBuf], origin: Window) -> Result<()> {
    let (connection, screen) = x11rb::connect(None)?;
    let atoms = Atoms::new(&connection)?.reply()?;
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id()?;
    connection.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().override_redirect(1),
    )?;
    connection.set_selection_owner(window, atoms.XdndSelection, CURRENT_TIME)?;
    let mut source = Source {
        connection,
        atoms,
        root,
        window,
        uris: uri_list(paths),
        target: None,
        accepted: false,
        asked: None,
        finished: false,
    };
    source.follow(origin)
}

impl Source {
    fn follow(&mut self, origin: Window) -> Result<()> {
        let mut last = None;
        loop {
            self.answer()?;
            let pointer = self.connection.query_pointer(self.root)?.reply()?;
            let keys = self.connection.query_keymap()?.reply()?.keys;
            if keys[ESCAPE / 8] & (1 << (ESCAPE % 8)) != 0 {
                return self.leave();
            }
            if !pointer.mask.contains(KeyButMask::BUTTON1) {
                return self.release();
            }
            let at = (pointer.root_x, pointer.root_y);
            let target = self.target_at(pointer.child, origin)?;
            if target != self.target {
                self.leave()?;
                self.target = target;
                last = None;
                if let Some(target) = target {
                    self.send(
                        target,
                        self.atoms.XdndEnter,
                        [target.version << 24, self.atoms.URI_LIST, NONE, NONE],
                    )?;
                }
            }
            // One question at a time, as the protocol asks.
            let waiting = self.asked.is_some_and(|asked| asked.elapsed() < ANSWER);
            if let Some(target) = self.target
                && !waiting
                && last != Some(at)
            {
                let position = (u32::from(at.0 as u16) << 16) | u32::from(at.1 as u16);
                self.send(
                    target,
                    self.atoms.XdndPosition,
                    [0, position, CURRENT_TIME, self.atoms.XdndActionCopy],
                )?;
                self.asked = Some(Instant::now());
                last = Some(at);
            }
            self.connection.flush()?;
            std::thread::sleep(POLL);
        }
    }

    /// The window under the pointer that takes drops: the first one down from the root that says
    /// so, which skips the window manager's frame. Nothing over the window the drag came from.
    fn target_at(&self, mut window: Window, origin: Window) -> Result<Option<Target>> {
        while window != NONE {
            if window == origin {
                return Ok(None);
            }
            if let Some(target) = self.accepts(window)? {
                return Ok(Some(target));
            }
            // A window can close between two questions.
            let Ok(pointer) = self.connection.query_pointer(window)?.reply() else {
                return Ok(None);
            };
            window = pointer.child;
        }
        // The desktop's icons can belong to the root, through a proxy.
        self.accepts(self.root)
    }

    fn accepts(&self, window: Window) -> Result<Option<Target>> {
        let to = match self.property(window, self.atoms.XdndProxy, AtomEnum::WINDOW)? {
            // A real proxy names itself. Anything else is left over from a program that crashed.
            Some(proxy)
                if self.property(proxy, self.atoms.XdndProxy, AtomEnum::WINDOW)? == Some(proxy) =>
            {
                proxy
            }
            _ => window,
        };
        Ok(self
            .property(to, self.atoms.XdndAware, AtomEnum::ATOM)?
            .map(|version| Target {
                window,
                to,
                version: version.min(VERSION),
            })
            .filter(|target| target.version >= 3))
    }

    fn property(&self, window: Window, name: Atom, kind: AtomEnum) -> Result<Option<u32>> {
        let reply = self
            .connection
            .get_property(false, window, name, kind, 0, 1)?
            .reply();
        Ok(reply
            .ok()
            .and_then(|reply| reply.value32().and_then(|mut values| values.next())))
    }

    /// Every message starts with this source's window.
    fn send(&self, target: Target, kind: Atom, rest: [u32; 4]) -> Result<()> {
        let [a, b, c, d] = rest;
        let message = ClientMessageEvent::new(32, target.window, kind, [self.window, a, b, c, d]);
        self.connection
            .send_event(false, target.to, EventMask::NO_EVENT, message)?;
        Ok(())
    }

    fn leave(&mut self) -> Result<()> {
        if let Some(target) = self.target.take() {
            self.send(target, self.atoms.XdndLeave, [0; 4])?;
            self.connection.flush()?;
        }
        self.accepted = false;
        self.asked = None;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        // The answer to the last question may still be on its way.
        let asked = Instant::now();
        while self.asked.is_some() && asked.elapsed() < ANSWER {
            self.answer()?;
            std::thread::sleep(POLL);
        }
        let Some(target) = self.target.filter(|_| self.accepted) else {
            return self.leave();
        };
        self.send(target, self.atoms.XdndDrop, [0, CURRENT_TIME, 0, 0])?;
        self.connection.flush()?;
        let dropped = Instant::now();
        while !self.finished && dropped.elapsed() < FINISH {
            self.answer()?;
            std::thread::sleep(POLL);
        }
        Ok(())
    }

    /// Deal with everything the target has sent.
    fn answer(&mut self) -> Result<()> {
        while let Some(event) = self.connection.poll_for_event()? {
            match event {
                Event::ClientMessage(message) if message.format == 32 => {
                    let [from, flags, ..] = message.data.as_data32();
                    if self.target.is_none_or(|target| target.window != from) {
                        continue;
                    }
                    if message.type_ == self.atoms.XdndStatus {
                        self.accepted = flags & 1 != 0;
                        self.asked = None;
                    } else if message.type_ == self.atoms.XdndFinished {
                        self.finished = true;
                    }
                }
                Event::SelectionRequest(request) => self.hand_over(&request)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn hand_over(&self, request: &SelectionRequestEvent) -> Result<()> {
        // Old programs leave out where to put the answer.
        let property = match request.property {
            NONE => request.target,
            property => property,
        };
        let known = if request.selection != self.atoms.XdndSelection {
            false
        } else if request.target == self.atoms.TARGETS {
            self.connection.change_property32(
                PropMode::REPLACE,
                request.requestor,
                property,
                AtomEnum::ATOM,
                &[self.atoms.TARGETS, self.atoms.URI_LIST],
            )?;
            true
        } else if request.target == self.atoms.URI_LIST {
            self.connection.change_property8(
                PropMode::REPLACE,
                request.requestor,
                property,
                self.atoms.URI_LIST,
                &self.uris,
            )?;
            true
        } else {
            false
        };
        let reply = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if known { property } else { NONE },
        };
        self.connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, reply)?;
        self.connection.flush().context("the X server went away")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::uri_list;

    #[test]
    fn file_names_are_escaped_one_to_a_line() {
        let list = uri_list(&["/tmp/a b/Plan 50%.eml".into(), "/tmp/é.eml".into()]);
        assert_eq!(
            String::from_utf8(list).unwrap(),
            "file:///tmp/a%20b/Plan%2050%25.eml\r\nfile:///tmp/%C3%A9.eml\r\n"
        );
    }
}
