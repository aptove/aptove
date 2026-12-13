/// A simple text buffer with a cursor position (measured in chars, not bytes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextInput {
    pub value: String,
    /// Cursor offset in **chars** (0 = before first char, len = after last char).
    pub cursor: usize,
}

impl TextInput {
    /// Create a new `TextInput` with the cursor at the end.
    pub fn new(value: String) -> Self {
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    /// Insert a character at the cursor position and advance the cursor.
    pub fn insert_char(&mut self, c: char) {
        let byte_idx = self.char_to_byte(self.cursor);
        self.value.insert(byte_idx, c);
        self.cursor += 1;
    }

    /// Delete the character before the cursor (like pressing Backspace).
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            let byte_idx = self.char_to_byte(self.cursor);
            self.value.remove(byte_idx);
        }
    }

    /// Delete the character at the cursor (like pressing Delete/forward-delete).
    pub fn delete(&mut self) {
        let len = self.value.chars().count();
        if self.cursor < len {
            let byte_idx = self.char_to_byte(self.cursor);
            self.value.remove(byte_idx);
        }
    }

    /// Move the cursor one character to the left.
    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    /// Move the cursor one character to the right.
    pub fn move_right(&mut self) {
        let len = self.value.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    /// Move the cursor to the beginning.
    pub fn home(&mut self) {
        self.cursor = 0;
    }

    /// Move the cursor to the end.
    pub fn end(&mut self) {
        self.cursor = self.value.chars().count();
    }

    /// Clear the entire input.
    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    /// The text before the cursor (for rendering).
    pub fn before_cursor(&self) -> &str {
        &self.value[..self.char_to_byte(self.cursor)]
    }

    /// The text from the cursor onward (for rendering).
    pub fn from_cursor(&self) -> &str {
        &self.value[self.char_to_byte(self.cursor)..]
    }

    /// The character at the cursor position, if any.
    pub fn cursor_char(&self) -> Option<char> {
        self.value[self.char_to_byte(self.cursor)..].chars().next()
    }

    /// Whether the underlying value is empty.
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    /// Convert a char offset to a byte offset. Clamps to string length.
    fn char_to_byte(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.value.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_places_cursor_at_end() {
        let ti = TextInput::new("hello".into());
        assert_eq!(ti.cursor, 5);
        assert_eq!(ti.value, "hello");
    }

    #[test]
    fn default_is_empty() {
        let ti = TextInput::default();
        assert!(ti.is_empty());
        assert_eq!(ti.cursor, 0);
    }

    #[test]
    fn insert_at_end() {
        let mut ti = TextInput::new("ab".into());
        ti.insert_char('c');
        assert_eq!(ti.value, "abc");
        assert_eq!(ti.cursor, 3);
    }

    #[test]
    fn insert_at_start() {
        let mut ti = TextInput::new("bc".into());
        ti.home();
        ti.insert_char('a');
        assert_eq!(ti.value, "abc");
        assert_eq!(ti.cursor, 1);
    }

    #[test]
    fn insert_at_middle() {
        let mut ti = TextInput::new("ac".into());
        ti.cursor = 1;
        ti.insert_char('b');
        assert_eq!(ti.value, "abc");
        assert_eq!(ti.cursor, 2);
    }

    #[test]
    fn backspace_at_end() {
        let mut ti = TextInput::new("abc".into());
        ti.backspace();
        assert_eq!(ti.value, "ab");
        assert_eq!(ti.cursor, 2);
    }

    #[test]
    fn backspace_at_middle() {
        let mut ti = TextInput::new("abc".into());
        ti.cursor = 2;
        ti.backspace();
        assert_eq!(ti.value, "ac");
        assert_eq!(ti.cursor, 1);
    }

    #[test]
    fn backspace_at_start_is_noop() {
        let mut ti = TextInput::new("abc".into());
        ti.home();
        ti.backspace();
        assert_eq!(ti.value, "abc");
        assert_eq!(ti.cursor, 0);
    }

    #[test]
    fn delete_at_start() {
        let mut ti = TextInput::new("abc".into());
        ti.home();
        ti.delete();
        assert_eq!(ti.value, "bc");
        assert_eq!(ti.cursor, 0);
    }

    #[test]
    fn delete_at_middle() {
        let mut ti = TextInput::new("abc".into());
        ti.cursor = 1;
        ti.delete();
        assert_eq!(ti.value, "ac");
        assert_eq!(ti.cursor, 1);
    }

    #[test]
    fn delete_at_end_is_noop() {
        let mut ti = TextInput::new("abc".into());
        ti.delete();
        assert_eq!(ti.value, "abc");
        assert_eq!(ti.cursor, 3);
    }

    #[test]
    fn move_left_right() {
        let mut ti = TextInput::new("abc".into());
        assert_eq!(ti.cursor, 3);
        ti.move_left();
        assert_eq!(ti.cursor, 2);
        ti.move_left();
        assert_eq!(ti.cursor, 1);
        ti.move_right();
        assert_eq!(ti.cursor, 2);
    }

    #[test]
    fn move_left_clamps_at_zero() {
        let mut ti = TextInput::new("a".into());
        ti.home();
        ti.move_left();
        assert_eq!(ti.cursor, 0);
    }

    #[test]
    fn move_right_clamps_at_len() {
        let mut ti = TextInput::new("a".into());
        ti.move_right();
        assert_eq!(ti.cursor, 1); // already at end
    }

    #[test]
    fn home_and_end() {
        let mut ti = TextInput::new("hello".into());
        ti.home();
        assert_eq!(ti.cursor, 0);
        ti.end();
        assert_eq!(ti.cursor, 5);
    }

    #[test]
    fn clear_resets_everything() {
        let mut ti = TextInput::new("hello".into());
        ti.clear();
        assert!(ti.is_empty());
        assert_eq!(ti.cursor, 0);
    }

    #[test]
    fn before_and_from_cursor() {
        let mut ti = TextInput::new("hello".into());
        ti.cursor = 2;
        assert_eq!(ti.before_cursor(), "he");
        assert_eq!(ti.from_cursor(), "llo");
        assert_eq!(ti.cursor_char(), Some('l'));
    }

    #[test]
    fn cursor_char_at_end_is_none() {
        let ti = TextInput::new("hi".into());
        assert_eq!(ti.cursor_char(), None);
    }

    #[test]
    fn multibyte_chars() {
        let mut ti = TextInput::new("aé".into()); // é is 2 bytes
        assert_eq!(ti.cursor, 2); // 2 chars
        ti.cursor = 1;
        ti.insert_char('x');
        assert_eq!(ti.value, "axé");
        assert_eq!(ti.cursor, 2);
        ti.backspace();
        assert_eq!(ti.value, "aé");
        assert_eq!(ti.cursor, 1);
    }

    #[test]
    fn empty_operations() {
        let mut ti = TextInput::default();
        ti.backspace();
        ti.delete();
        ti.move_left();
        ti.move_right();
        assert!(ti.is_empty());
        assert_eq!(ti.cursor, 0);
        assert_eq!(ti.before_cursor(), "");
        assert_eq!(ti.from_cursor(), "");
        assert_eq!(ti.cursor_char(), None);
    }
}
