//! JSON that comes back out as it went in, for editing files people also
//! edit, such as an agent harness's settings: keys keep their order, and
//! numbers and strings keep exactly how they were written. Only what's
//! added is new, written with the file's own indentation.

/// A JSON value. Numbers and strings keep their text as written.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The number's text, such as `1e2`.
    Number(String),
    /// The string's text between its quotes, escapes as written, and what
    /// it says.
    String {
        raw: String,
        value: String,
    },
    Array(Vec<Json>),
    /// Keys in the order they came, by what they say, with their text.
    Object(Vec<(Key, Json)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub raw: String,
    pub value: String,
}

impl Key {
    fn new(value: &str) -> Key {
        Key {
            raw: escape(value),
            value: value.to_owned(),
        }
    }
}

/// Why text isn't JSON, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    reason: &'static str,
    at: usize,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} at byte {}", self.reason, self.at)
    }
}

impl std::error::Error for ParseError {}

impl Json {
    /// Parses strict JSON; comments, trailing commas, and anything after
    /// the value are refused.
    pub fn parse(text: &str) -> Result<Json, ParseError> {
        let mut parser = Parser {
            text,
            bytes: text.as_bytes(),
            at: 0,
            depth: 0,
        };
        let value = parser.value()?;
        parser.whitespace();
        if parser.at != parser.bytes.len() {
            return Err(parser.error("something after the value"));
        }
        Ok(value)
    }

    /// Written with `indent` per level, and a final newline.
    pub fn to_text(&self, indent: &str) -> String {
        let mut out = String::new();
        self.write(&mut out, indent, 0);
        out.push('\n');
        out
    }

    fn write(&self, out: &mut String, indent: &str, level: usize) {
        let pad = |out: &mut String, level: usize| {
            out.push('\n');
            for _ in 0..level {
                out.push_str(indent);
            }
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Json::Number(text) => out.push_str(text),
            Json::String { raw, .. } => {
                out.push('"');
                out.push_str(raw);
                out.push('"');
            }
            Json::Array(items) if items.is_empty() => out.push_str("[]"),
            Json::Array(items) => {
                out.push('[');
                for (n, item) in items.iter().enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    pad(out, level + 1);
                    item.write(out, indent, level + 1);
                }
                pad(out, level);
                out.push(']');
            }
            Json::Object(entries) if entries.is_empty() => out.push_str("{}"),
            Json::Object(entries) => {
                out.push('{');
                for (n, (key, value)) in entries.iter().enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    pad(out, level + 1);
                    out.push('"');
                    out.push_str(&key.raw);
                    out.push_str("\": ");
                    value.write(out, indent, level + 1);
                }
                pad(out, level);
                out.push('}');
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(entries) => entries
                .iter()
                .rev()
                .find(|(name, _)| name.value == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// The value under `key`, made `default` first if it's missing. `None`
    /// if this isn't an object.
    pub fn entry(&mut self, key: &str, default: Json) -> Option<&mut Json> {
        let Json::Object(entries) = self else {
            return None;
        };
        // A key given twice means its last value, as JSON parsers read it.
        let index = match entries.iter().rposition(|(name, _)| name.value == key) {
            Some(index) => index,
            None => {
                entries.push((Key::new(key), default));
                entries.len() - 1
            }
        };
        Some(&mut entries[index].1)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }
}

/// A string's text between quotes, as JSON writes it.
fn escape(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The indentation a file's JSON uses, from its first indented line, or
/// two spaces.
pub fn indent_of(text: &str) -> String {
    text.lines()
        .map(|line| {
            let trimmed = line.trim_start_matches([' ', '\t']);
            &line[..line.len() - trimmed.len()]
        })
        .find(|indent| !indent.is_empty())
        .unwrap_or("  ")
        .to_owned()
}

/// The most nested a document may be, so a hostile file can't exhaust the
/// stack.
const MAX_DEPTH: usize = 128;

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn error(&self, reason: &'static str) -> ParseError {
        ParseError {
            reason,
            at: self.at,
        }
    }

    fn whitespace(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, ParseError> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(self.error("an unknown word"))
        }
    }

    fn value(&mut self) -> Result<Json, ParseError> {
        self.whitespace();
        match self.bytes.get(self.at) {
            None => Err(self.error("the end, where a value should be")),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => {
                let (raw, value) = self.string()?;
                Ok(Json::String { raw, value })
            }
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("something that isn't a value")),
        }
    }

    fn nested(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("values nested too deep"));
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Json, ParseError> {
        self.nested()?;
        self.at += 1;
        let mut entries = Vec::new();
        self.whitespace();
        if self.bytes.get(self.at) == Some(&b'}') {
            self.at += 1;
            self.depth -= 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.whitespace();
            if self.bytes.get(self.at) != Some(&b'"') {
                return Err(self.error("a key that isn't a string"));
            }
            let (raw, value) = self.string()?;
            self.whitespace();
            if self.bytes.get(self.at) != Some(&b':') {
                return Err(self.error("a key without a colon"));
            }
            self.at += 1;
            entries.push((Key { raw, value }, self.value()?));
            self.whitespace();
            match self.bytes.get(self.at) {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Json::Object(entries));
                }
                _ => return Err(self.error("an object that doesn't go on or end")),
            }
        }
    }

    fn array(&mut self) -> Result<Json, ParseError> {
        self.nested()?;
        self.at += 1;
        let mut items = Vec::new();
        self.whitespace();
        if self.bytes.get(self.at) == Some(&b']') {
            self.at += 1;
            self.depth -= 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.whitespace();
            match self.bytes.get(self.at) {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(self.error("a list that doesn't go on or end")),
            }
        }
    }

    /// A string: its text between the quotes, and what it says.
    fn string(&mut self) -> Result<(String, String), ParseError> {
        self.at += 1;
        let start = self.at;
        let mut value = String::new();
        loop {
            let Some(&byte) = self.bytes.get(self.at) else {
                return Err(self.error("a string that doesn't end"));
            };
            match byte {
                b'"' => {
                    let raw = self.text[start..self.at].to_owned();
                    self.at += 1;
                    return Ok((raw, value));
                }
                b'\\' => {
                    self.at += 1;
                    let escaped = match self.bytes.get(self.at) {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => {
                            let code = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&code) {
                                // The first half of a pair; the second follows.
                                if !self.bytes[self.at + 1..].starts_with(b"\\u") {
                                    return Err(self.error("half a surrogate pair"));
                                }
                                self.at += 2;
                                let low = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&low) {
                                    return Err(self.error("half a surrogate pair"));
                                }
                                0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00)
                            } else {
                                code
                            };
                            char::from_u32(code).ok_or_else(|| self.error("a bad \\u escape"))?
                        }
                        _ => return Err(self.error("an unknown escape")),
                    };
                    value.push(escaped);
                    self.at += 1;
                }
                0..0x20 => return Err(self.error("a control character in a string")),
                _ => {
                    // Strings start and end on ASCII, so `at` is on a
                    // character's first byte.
                    let c = self.text[self.at..].chars().next().expect("not at the end");
                    value.push(c);
                    self.at += c.len_utf8();
                }
            }
        }
    }

    /// The four hex digits after `\u`, leaving `at` on the last.
    fn hex4(&mut self) -> Result<u32, ParseError> {
        let digits = self
            .bytes
            .get(self.at + 1..self.at + 5)
            .filter(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u32::from_str_radix(digits, 16).ok())
            .ok_or_else(|| self.error("a bad \\u escape"))?;
        self.at += 4;
        Ok(digits)
    }

    fn number(&mut self) -> Result<Json, ParseError> {
        let start = self.at;
        let digits = |parser: &mut Parser| {
            let from = parser.at;
            while matches!(parser.bytes.get(parser.at), Some(b'0'..=b'9')) {
                parser.at += 1;
            }
            parser.at > from
        };
        if self.bytes.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        let first = self.at;
        if !digits(self) {
            return Err(self.error("a number without digits"));
        }
        if self.bytes[first] == b'0' && self.at - first > 1 {
            return Err(self.error("a number with a leading zero"));
        }
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            if !digits(self) {
                return Err(self.error("a number without digits after its point"));
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !digits(self) {
                return Err(self.error("a number without digits in its exponent"));
            }
        }
        Ok(Json::Number(self.text[start..self.at].to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_written_comes_back_as_it_was() {
        let text = "{\n    \"zebra\": 12345678901234567890123,\n    \"apple\": [\n        1e2,\n        \"caf\\u00e9 \\/ \\\"q\\\"\",\n        true,\n        null\n    ],\n    \"mango\": {}\n}\n";
        let json = Json::parse(text).unwrap();
        assert_eq!(json.to_text(&indent_of(text)), text);
        assert_eq!(
            json.get("apple").unwrap().as_array().unwrap()[1].as_str(),
            Some("café / \"q\"")
        );
    }

    #[test]
    fn what_isnt_strict_json_is_refused() {
        for text in [
            "{ // c\n}",
            "[1,]",
            "{\"a\": 1} x",
            "{'a': 1}",
            "01",
            "\"\\u+123\"",
            "\"\\ud800\"",
        ] {
            assert!(Json::parse(text).is_err(), "{text}");
        }
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(Json::parse(&deep).is_err());
        assert!(Json::parse("\"\\ud83d\\ude00\"").unwrap().as_str() == Some("😀"));
    }
}
