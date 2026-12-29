//! Key representation (independent of the terminal library), the thread
//! that reads the terminal, and the single-line editor behind the input box
//! and dialog fields.

use std::io;
use std::thread;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::sync::mpsc;

use super::TermEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    pub ctrl: bool,
    pub alt: bool,
}

impl KeyInput {
    /// `key` without modifiers.
    #[cfg(test)]
    pub fn new(key: Key) -> Self {
        Self {
            key,
            ctrl: false,
            alt: false,
        }
    }

    #[cfg(test)]
    pub fn char(c: char) -> Self {
        Self::new(Key::Char(c))
    }

    /// Ctrl + `c`.
    #[cfg(test)]
    pub fn ctrl(c: char) -> Self {
        Self {
            ctrl: true,
            ..Self::char(c)
        }
    }

    /// A plain printable character (no ctrl/alt).
    pub fn printable(&self) -> Option<char> {
        match self.key {
            Key::Char(c) if !self.ctrl && !self.alt => Some(c),
            _ => None,
        }
    }
}

/// The key `event` stands for; `None` for releases and keys the TUI does
/// not use. Shift is part of the character (or `BackTab`), not a flag.
pub fn key_input(event: &KeyEvent) -> Option<KeyInput> {
    if event.kind == KeyEventKind::Release {
        return None;
    }
    let key = match event.code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        _ => return None,
    };
    Some(KeyInput {
        key,
        ctrl: event.modifiers.contains(KeyModifiers::CONTROL),
        alt: event.modifiers.contains(KeyModifiers::ALT),
    })
}

/// The TUI's view of a terminal event: keys, resizes and pastes, nothing
/// else.
pub fn term_event(event: Event) -> Option<TermEvent> {
    match event {
        Event::Key(key) => key_input(&key).map(TermEvent::Key),
        Event::Resize(width, height) => Some(TermEvent::Resize { width, height }),
        Event::Paste(text) => Some(TermEvent::Paste(text)),
        _ => None,
    }
}

/// How often the input thread looks whether the TUI is gone.
const INPUT_POLL: Duration = Duration::from_millis(100);

/// Read the terminal on a thread of its own and send keys and resizes to
/// `events`. The thread ends when `events` closes (checked every 100 ms) or
/// reading fails; the closed channel then tells the loop.
pub fn spawn_reader(events: mpsc::UnboundedSender<TermEvent>) -> io::Result<()> {
    thread::Builder::new()
        .name("dgc-tui-input".to_owned())
        .spawn(move || {
            while !events.is_closed() {
                match event::poll(INPUT_POLL) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => return,
                }
                let Ok(event) = event::read() else {
                    return;
                };
                if let Some(event) = term_event(event)
                    && events.send(event).is_err()
                {
                    return;
                }
            }
        })?;
    Ok(())
}

/// A text field. Only the conversation composer inserts explicit line breaks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEditor {
    text: String,
    /// Byte offset of the cursor, always on a char boundary.
    cursor: usize,
}

impl LineEditor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Number of characters before the cursor (for placing the cursor).
    pub fn cursor_chars(&self) -> usize {
        self.text[..self.cursor].chars().count()
    }

    /// Replace the content; the cursor goes to the end.
    pub fn set_text(&mut self, text: &str) {
        self.text = text.to_owned();
        self.cursor = self.text.len();
    }

    /// The content, leaving the editor empty.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    /// Insert at the cursor; control characters (a newline included) are ignored.
    pub fn insert(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub(super) fn newline(&mut self) {
        self.text.insert(self.cursor, '\n');
        self.cursor += 1;
    }

    pub(super) fn visible_lines(&self, height: usize) -> (usize, Vec<Self>) {
        if height == 0 {
            return (0, vec![]);
        }
        let current = self.text[..self.cursor].matches('\n').count();
        let start = (current + 1).saturating_sub(height);
        let col = self.text[..self.cursor]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .len();
        let rows = self
            .text
            .split('\n')
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(i, line)| Self {
                text: line.to_owned(),
                cursor: if i == current { col } else { 0 },
            })
            .collect();
        (current - start, rows)
    }

    pub(super) fn complete_path(&mut self, root: &std::path::Path) -> Result<(), String> {
        let token = self.text[..self.cursor]
            .rsplit(char::is_whitespace)
            .next()
            .unwrap_or("");
        let prefix = token.strip_prefix('@').ok_or("Type @path before Ctrl-F")?;
        let (dir, part) = prefix.rsplit_once('/').unwrap_or((".", prefix));
        let mut path = root.to_owned();
        if prefix.starts_with('/') || root.is_symlink() {
            return Err("Choose a workspace path".into());
        }
        for component in dir.split('/') {
            if component == "." {
                continue;
            }
            if matches!(component, ".." | ".git" | "") {
                return Err("Choose a workspace path".into());
            }
            path.push(component);
            if path.is_symlink() {
                return Err("Cannot complete a symlink".into());
            }
        }
        let mut found = Vec::new();
        for (i, item) in std::fs::read_dir(path)
            .map_err(|_| "Cannot read directory")?
            .enumerate()
        {
            if i >= 4096 {
                return Err("Directory too large".into());
            }
            let item = item.map_err(|_| "Cannot read entry")?;
            let Ok(mut name) = item.file_name().into_string() else {
                continue;
            };
            if !name.starts_with(part)
                || name == ".git"
                || name.chars().any(char::is_whitespace)
                || crate::output::escape_line(&name) != name
            {
                continue;
            }
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() {
                name.push('/');
            } else if !kind.is_file() {
                continue;
            }
            found.push(name);
        }
        found.sort();
        match found.as_slice() {
            [] => Err("No matching path".into()),
            [only] => {
                self.paste(&only[part.len()..]);
                Ok(())
            }
            many => Err(format!("Matches: {}", many[..many.len().min(6)].join("  "))),
        }
    }

    /// Insert pasted text at the cursor on this one line: each line break
    /// (`\r\n`, `\n`, `\r`) and tab becomes one space, other control
    /// characters are dropped.
    pub fn paste(&mut self, text: &str) {
        for c in text.replace("\r\n", "\n").chars() {
            match c {
                '\n' | '\r' | '\t' => self.insert(' '),
                c => self.insert(c),
            }
        }
    }

    pub fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Delete everything before the cursor.
    pub fn kill_to_start(&mut self) {
        self.text.drain(..self.cursor);
        self.cursor = 0;
    }

    /// Apply an editing key: characters, Backspace, Delete, Left, Right,
    /// Home, End and Ctrl-U. Returns whether the key was an editing key.
    pub fn handle(&mut self, key: &KeyInput) -> bool {
        if key.ctrl {
            if key.key == Key::Char('u') {
                self.kill_to_start();
                return true;
            }
            return false;
        }
        if let Some(c) = key.printable() {
            self.insert(c);
            return true;
        }
        match key.key {
            Key::Backspace => self.backspace(),
            Key::Delete => self.delete(),
            Key::Left => self.left(),
            Key::Right => self.right(),
            Key::Home => self.home(),
            Key::End => self.end(),
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn m18_local_file_completion_and_multiline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/日本.rs"), "ignored").unwrap();
        std::os::unix::fs::symlink("src", dir.path().join("link")).unwrap();
        let mut e = LineEditor::default();
        for prefix in ["@../", "@/", "@link/", "@.git/"] {
            e.set_text(prefix);
            assert!(e.complete_path(dir.path()).is_err());
        }
        e.set_text("review @sr");
        e.complete_path(dir.path()).unwrap();
        e.insert('日');
        e.complete_path(dir.path()).unwrap();
        e.newline();
        e.paste("a\nb");
        assert_eq!(e.text(), "review @src/日本.rs\na b");
        assert_eq!(e.visible_lines(1).1[0].text(), "a b");
        assert_eq!(e.visible_lines(0), (0, vec![]));
    }

    fn type_str(editor: &mut LineEditor, text: &str) {
        for c in text.chars() {
            assert!(editor.handle(&KeyInput::char(c)));
        }
    }

    #[test]
    fn line_editor_edits() {
        let mut e = LineEditor::default();
        type_str(&mut e, "héllo");
        assert_eq!(e.text(), "héllo");
        assert_eq!(e.cursor_chars(), 5);

        e.handle(&KeyInput::new(Key::Left));
        e.handle(&KeyInput::new(Key::Left));
        e.handle(&KeyInput::char('X'));
        assert_eq!(e.text(), "hélXlo");
        e.handle(&KeyInput::new(Key::Backspace));
        assert_eq!(e.text(), "héllo");
        e.handle(&KeyInput::new(Key::Delete));
        assert_eq!(e.text(), "hélo");

        e.handle(&KeyInput::new(Key::Home));
        assert_eq!(e.cursor_chars(), 0);
        e.handle(&KeyInput::new(Key::Backspace));
        assert_eq!(e.text(), "hélo", "backspace at the start does nothing");
        e.handle(&KeyInput::new(Key::End));
        e.handle(&KeyInput::new(Key::Delete));
        assert_eq!(e.text(), "hélo", "delete at the end does nothing");
        e.handle(&KeyInput::new(Key::Right));
        assert_eq!(e.cursor_chars(), 4);

        e.handle(&KeyInput::new(Key::Left));
        e.handle(&KeyInput::ctrl('u'));
        assert_eq!(e.text(), "o", "ctrl-u deletes before the cursor");
        assert_eq!(e.cursor_chars(), 0);

        assert_eq!(e.take(), "o");
        assert!(e.is_empty());
    }

    #[test]
    fn crossterm_keys_convert_to_key_input() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
        let press = |code, modifiers| key_input(&KeyEvent::new(code, modifiers));
        let none = KeyModifiers::NONE;
        assert_eq!(press(KeyCode::Char('a'), none), Some(KeyInput::char('a')));
        assert_eq!(
            press(KeyCode::Char('A'), KeyModifiers::SHIFT),
            Some(KeyInput::char('A')),
            "shift is already in the character"
        );
        assert_eq!(
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(KeyInput::ctrl('c'))
        );
        assert_eq!(
            press(KeyCode::Char('x'), KeyModifiers::ALT),
            Some(KeyInput {
                key: Key::Char('x'),
                ctrl: false,
                alt: true
            })
        );
        for (code, key) in [
            (KeyCode::Enter, Key::Enter),
            (KeyCode::Esc, Key::Esc),
            (KeyCode::Tab, Key::Tab),
            (KeyCode::BackTab, Key::BackTab),
            (KeyCode::Backspace, Key::Backspace),
            (KeyCode::Delete, Key::Delete),
            (KeyCode::Left, Key::Left),
            (KeyCode::Right, Key::Right),
            (KeyCode::Up, Key::Up),
            (KeyCode::Down, Key::Down),
            (KeyCode::Home, Key::Home),
            (KeyCode::End, Key::End),
            (KeyCode::PageUp, Key::PageUp),
            (KeyCode::PageDown, Key::PageDown),
        ] {
            assert_eq!(press(code, none), Some(KeyInput::new(key)), "{code:?}");
        }
        assert_eq!(
            press(KeyCode::BackTab, KeyModifiers::SHIFT),
            Some(KeyInput::new(Key::BackTab)),
            "shift-tab arrives as BackTab with SHIFT"
        );
        assert_eq!(press(KeyCode::F(1), none), None, "unused keys are dropped");
        assert_eq!(press(KeyCode::Insert, none), None);

        let mut release = KeyEvent::new(KeyCode::Char('a'), none);
        release.kind = KeyEventKind::Release;
        assert_eq!(key_input(&release), None, "only presses count");
        let mut repeat = KeyEvent::new(KeyCode::Down, none);
        repeat.kind = KeyEventKind::Repeat;
        assert_eq!(key_input(&repeat), Some(KeyInput::new(Key::Down)));
    }

    #[test]
    fn terminal_events_convert_keys_and_resizes() {
        use super::super::TermEvent;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let key = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(term_event(key), Some(TermEvent::Key(KeyInput::char('q'))));
        assert_eq!(
            term_event(Event::Resize(120, 40)),
            Some(TermEvent::Resize {
                width: 120,
                height: 40
            })
        );
        assert_eq!(term_event(Event::FocusGained), None);
    }

    #[test]
    fn terminal_pastes_convert_to_one_event() {
        use super::super::TermEvent;
        use crossterm::event::Event;
        assert_eq!(
            term_event(Event::Paste("a\n\tb".to_owned())),
            Some(TermEvent::Paste("a\n\tb".to_owned())),
            "a paste stays whole: its newlines and tabs are not keys"
        );
    }

    #[test]
    fn line_editor_pastes_on_one_line() {
        let mut e = LineEditor::default();
        type_str(&mut e, "ab");
        e.handle(&KeyInput::new(Key::Left));
        e.paste("1\n2\t3\r\n4\r5\x1b");
        assert_eq!(e.text(), "a1 2 3 4 5b", "breaks and tabs become spaces");
        assert_eq!(e.cursor_chars(), 10, "the cursor follows the paste");
    }

    #[test]
    fn line_editor_ignores_controls_and_other_keys() {
        let mut e = LineEditor::default();
        e.insert('\n');
        e.insert('\x1b');
        assert!(e.is_empty());
        assert!(!e.handle(&KeyInput::new(Key::Enter)));
        assert!(!e.handle(&KeyInput::new(Key::Up)));
        assert!(!e.handle(&KeyInput::ctrl('c')));
        assert!(e.is_empty());
    }
}
