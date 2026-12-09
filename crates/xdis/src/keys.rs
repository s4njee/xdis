//! Keys typed at the full-screen view: one key at a time, not echoed, while Ctrl-C and the other
//! signal keys still work. While a question waits for an answer, input is read as lines again,
//! echoed as usual.

use std::io::{self, IsTerminal};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::termios::{tcgetattr, tcsetattr, LocalFlags, SetArg, SpecialCharacterIndices, Termios};

/// A key the view acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The next or previous machine.
    Next,
    Previous,
    /// Machine `n` (from 0), by its number key.
    Machine(usize),
    /// One core more or fewer for the chosen machine.
    More,
    Fewer,
}

/// What the reader sends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    /// A line typed while a question waited, or `None` once input is closed.
    Line(Option<String>),
}

/// The terminal's settings before the reader changed them, to put back on exit.
static ORIGINAL: Mutex<Option<Termios>> = Mutex::new(None);

/// Puts the terminal's settings back (on exit, and from a panic).
pub fn restore() {
    if let Some(t) = ORIGINAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tcsetattr(io::stdin().as_fd(), SetArg::TCSANOW, t);
    }
}

/// The reader: keys one at a time, or lines while [`Keys::lines`] is set.
#[derive(Clone)]
pub struct Keys {
    lines: Arc<AtomicBool>,
}

impl Keys {
    /// Starts reading stdin when it is a terminal; `send` returns false when nobody listens any
    /// more, which ends the reader.
    pub fn start(send: impl Fn(Input) -> bool + Send + 'static) -> Option<Keys> {
        if !io::stdin().is_terminal() {
            return None;
        }
        let original = tcgetattr(io::stdin().as_fd()).ok()?;
        *ORIGINAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(original.clone());
        let mut keys_mode = original.clone();
        keys_mode
            .local_flags
            .remove(LocalFlags::ICANON | LocalFlags::ECHO);
        keys_mode.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        keys_mode.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        let keys = Keys {
            lines: Arc::new(AtomicBool::new(false)),
        };
        let lines = keys.lines.clone();
        thread::spawn(move || {
            let stdin = io::stdin();
            let fd = stdin.as_fd();
            let mut in_lines = true;
            let mut parser = Parser::default();
            let mut line = Vec::new();
            loop {
                let want_lines = lines.load(Ordering::SeqCst);
                if want_lines != in_lines {
                    let mode = if want_lines { &original } else { &keys_mode };
                    let _ = tcsetattr(fd, SetArg::TCSANOW, mode);
                    in_lines = want_lines;
                    line.clear();
                }
                let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
                match poll(&mut fds, PollTimeout::from(100u16)) {
                    Ok(0) => continue,
                    Ok(_) => {}
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => return,
                }
                let mut buf = [0u8; 64];
                let n = match nix::unistd::read(fd, &mut buf) {
                    Ok(0) => {
                        send(Input::Line(None));
                        return;
                    }
                    Ok(n) => n,
                    Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
                    Err(_) => return,
                };
                for &b in &buf[..n] {
                    let alive = if in_lines {
                        if b == b'\n' {
                            let text = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
                            line.clear();
                            send(Input::Line(Some(text)))
                        } else {
                            line.push(b);
                            true
                        }
                    } else {
                        parser.feed(b).is_none_or(|k| send(Input::Key(k)))
                    };
                    if !alive {
                        restore();
                        return;
                    }
                }
            }
        });
        // Keys from now on.
        keys.lines(false);
        Some(keys)
    }

    /// Lines (for answering a question) or keys.
    pub fn lines(&self, on: bool) {
        self.lines.store(on, Ordering::SeqCst);
    }
}

/// Turns bytes into keys: arrows (as `ESC [ A` or `ESC O A`), Tab, + and -, vi's hjkl, digits.
#[derive(Default)]
struct Parser {
    /// 0: plain; 1: after ESC; 2: after ESC [ or ESC O.
    state: u8,
}

impl Parser {
    fn feed(&mut self, b: u8) -> Option<Key> {
        match (self.state, b) {
            (0, 0x1b) => {
                self.state = 1;
                None
            }
            (1, b'[' | b'O') => {
                self.state = 2;
                None
            }
            (2, b'A') => self.done(Key::More),
            (2, b'B') => self.done(Key::Fewer),
            (2, b'C') => self.done(Key::Next),
            (2, b'D') => self.done(Key::Previous),
            // The rest of a sequence we do not use, up to its final byte.
            (2, 0x40..=0x7e) => self.done_none(),
            (2, _) => None,
            (1, _) => self.done_none(),
            (_, b'\t' | b'l') => Some(Key::Next),
            (_, b'h') => Some(Key::Previous),
            (_, b'+' | b'=' | b'k') => Some(Key::More),
            (_, b'-' | b'_' | b'j') => Some(Key::Fewer),
            (_, b'1'..=b'9') => Some(Key::Machine(usize::from(b - b'1'))),
            _ => None,
        }
    }

    fn done(&mut self, key: Key) -> Option<Key> {
        self.state = 0;
        Some(key)
    }

    fn done_none(&mut self) -> Option<Key> {
        self.state = 0;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut p = Parser::default();
        bytes.iter().filter_map(|&b| p.feed(b)).collect()
    }

    #[test]
    fn arrows_tab_and_signs_are_keys() {
        assert_eq!(
            keys(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1bOA\t+-=_2"),
            [
                Key::More,
                Key::Fewer,
                Key::Next,
                Key::Previous,
                Key::More,
                Key::Next,
                Key::More,
                Key::Fewer,
                Key::More,
                Key::Fewer,
                Key::Machine(1),
            ]
        );
        // Other sequences (F5, a bare Escape followed by a letter) are dropped whole.
        assert_eq!(keys(b"\x1b[15~x\x1bq+"), [Key::More]);
    }
}
