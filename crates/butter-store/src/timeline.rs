//! Timeline events: what produced a change, such as prompts, replies, tool
//! calls, and edits, and their encoding.
//!
//! Events aren't content-addressed objects. Each is encoded on its own, so
//! timelines can be stored in files that can be rewritten to redact an event
//! or deleted outright.

use crate::encoding::{DecodeError, Reader, Writer};
use crate::id::ObjectId;
use crate::object::{Agent, Timestamp, read_agent, read_timestamp, write_agent, write_timestamp};

/// Version 2 added findings; version 1 events decode without any.
const FORMAT_VERSION: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub time: Timestamp,
    pub actor: Actor,
    pub kind: EventKind,
    /// Secrets found in the event's text, sorted by position. They stay in
    /// the local timeline and are shown, and later pushed, redacted.
    pub findings: Vec<Finding>,
}

/// A secret in an event's text: the text of a prompt, reply, or summary, a
/// tool call's input, or a marker's label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The ID of the scanner rule that matched.
    pub rule: String,
    /// The secret's byte range in the text.
    pub start: u32,
    pub end: u32,
}

/// Who caused an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Person { name: String, email: String },
    Agent(Agent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// A message a person sent an agent.
    Prompt { text: String },
    /// An agent's reply or reasoning.
    Reply { text: String },
    /// A tool an agent called, with its input as JSON text. Tool output isn't
    /// recorded.
    ToolCall { tool: String, input: String },
    /// The files changed from one tree to another.
    Edit { before: ObjectId, after: ObjectId },
    /// A boundary in the timeline, such as the start of a turn.
    Marker { label: String },
    /// A summary written by an agent or a person.
    Summary { text: String },
    /// A reviewer removed the text of the event at `event`, counting from
    /// zero. `statement` is the signed redaction.
    Redaction { event: u64, statement: String },
    /// A reviewer said a finding in the event at `event` isn't a secret.
    /// `statement` is the signed unredaction, naming the finding.
    Unredaction { event: u64, statement: String },
}

impl EventKind {
    /// The text findings refer to, if this kind has any.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Prompt { text } | Self::Reply { text } | Self::Summary { text } => Some(text),
            Self::ToolCall { input, .. } => Some(input),
            Self::Marker { label } => Some(label),
            Self::Edit { .. } | Self::Redaction { .. } | Self::Unredaction { .. } => None,
        }
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Prompt { text } | Self::Reply { text } | Self::Summary { text } => Some(text),
            Self::ToolCall { input, .. } => Some(input),
            Self::Marker { label } => Some(label),
            Self::Edit { .. } | Self::Redaction { .. } | Self::Unredaction { .. } => None,
        }
    }

    /// The event with its text replaced by `replacement` and its findings
    /// dropped. Events without text are unchanged.
    pub fn without_text(mut self, replacement: &str) -> EventKind {
        if let Some(text) = self.text_mut() {
            *text = replacement.to_owned();
        }
        // A tool's name can say something too.
        if let Self::ToolCall { tool, .. } = &mut self {
            *tool = replacement.to_owned();
        }
        self
    }

    fn tag(&self) -> u8 {
        match self {
            Self::Prompt { .. } => 1,
            Self::Reply { .. } => 2,
            Self::ToolCall { .. } => 3,
            Self::Edit { .. } => 4,
            Self::Marker { .. } => 5,
            Self::Summary { .. } => 6,
            Self::Redaction { .. } => 7,
            Self::Unredaction { .. } => 8,
        }
    }
}

fn write_event(w: &mut Writer, event: &Event) {
    write_timestamp(w, &event.time);
    match &event.actor {
        Actor::Person { name, email } => {
            w.u8(1);
            w.str(name);
            w.str(email);
        }
        Actor::Agent(agent) => {
            w.u8(2);
            write_agent(w, agent);
        }
    }
    w.u8(event.kind.tag());
    match &event.kind {
        EventKind::Prompt { text } | EventKind::Reply { text } | EventKind::Summary { text } => {
            w.str(text)
        }
        EventKind::ToolCall { tool, input } => {
            w.str(tool);
            w.str(input);
        }
        EventKind::Edit { before, after } => {
            w.object_id(before);
            w.object_id(after);
        }
        EventKind::Marker { label } => w.str(label),
        EventKind::Redaction { event, statement } | EventKind::Unredaction { event, statement } => {
            w.u64(*event);
            w.str(statement);
        }
    }
    w.u64(event.findings.len() as u64);
    for finding in &event.findings {
        w.str(&finding.rule);
        w.u64(finding.start.into());
        w.u64(finding.end.into());
    }
}

fn read_event(r: &mut Reader, version: u8) -> Result<Event, DecodeError> {
    let time = read_timestamp(r)?;
    let actor = match r.u8()? {
        1 => Actor::Person {
            name: r.str()?.to_owned(),
            email: r.str()?.to_owned(),
        },
        2 => Actor::Agent(read_agent(r)?),
        _ => return Err(DecodeError::new("unknown actor kind")),
    };
    let kind = match r.u8()? {
        1 => EventKind::Prompt {
            text: r.str()?.to_owned(),
        },
        2 => EventKind::Reply {
            text: r.str()?.to_owned(),
        },
        3 => EventKind::ToolCall {
            tool: r.str()?.to_owned(),
            input: r.str()?.to_owned(),
        },
        4 => EventKind::Edit {
            before: r.object_id()?,
            after: r.object_id()?,
        },
        5 => EventKind::Marker {
            label: r.str()?.to_owned(),
        },
        6 => EventKind::Summary {
            text: r.str()?.to_owned(),
        },
        7 => EventKind::Redaction {
            event: r.u64()?,
            statement: r.str()?.to_owned(),
        },
        8 => EventKind::Unredaction {
            event: r.u64()?,
            statement: r.str()?.to_owned(),
        },
        _ => return Err(DecodeError::new("unknown event kind")),
    };
    let mut findings = Vec::new();
    if version >= 2 {
        let text_len = kind.text().map_or(0, str::len);
        let count = r.u64()?;
        for _ in 0..count {
            let rule = r.str()?.to_owned();
            let start = r.u64()?;
            let end = r.u64()?;
            let in_text = start <= end && end <= text_len as u64;
            let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(end)) else {
                return Err(DecodeError::new("finding out of range"));
            };
            if !in_text {
                return Err(DecodeError::new("finding out of range"));
            }
            findings.push(Finding { rule, start, end });
        }
    }
    Ok(Event {
        time,
        actor,
        kind,
        findings,
    })
}

impl Event {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        write_event(&mut w, self);
        w.into_bytes()
    }

    pub fn decode(data: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(data);
        let version = r.u8()?;
        if !(1..=FORMAT_VERSION).contains(&version) {
            return Err(DecodeError::new(format!(
                "unsupported format version {version}"
            )));
        }
        let event = read_event(&mut r, version)?;
        r.finish()?;
        Ok(event)
    }

    /// The event with each of `findings` in its text replaced by
    /// `[auto-redacted: <rule>]`, and no findings of its own, so nothing about
    /// where the secrets were remains. Overlapping findings are replaced
    /// together, naming the first rule. Ranges are widened to character
    /// boundaries.
    pub fn redacted_with(&self, findings: &[Finding]) -> Event {
        let mut event = self.clone();
        event.findings.clear();
        if let Some(text) = event.kind.text_mut() {
            *text = redact_text(text, findings);
        }
        event
    }
}

/// `text` with each finding replaced by `[auto-redacted: <rule>]`.
/// Overlapping findings are replaced together, and ranges that split a
/// character are widened to whole characters.
pub fn redact_text(text: &str, findings: &[Finding]) -> String {
    let mut sorted: Vec<&Finding> = findings.iter().collect();
    sorted.sort_by_key(|finding| (finding.start, finding.end));

    let mut redacted = String::with_capacity(text.len());
    let mut at = 0;
    let mut sorted = sorted.into_iter().peekable();
    while let Some(finding) = sorted.next() {
        let mut start = (finding.start as usize).clamp(at, text.len());
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = (finding.end as usize).min(text.len());
        while let Some(next) = sorted.next_if(|next| (next.start as usize) < end) {
            end = end.max((next.end as usize).min(text.len()));
        }
        while !text.is_char_boundary(end) {
            end += 1;
        }
        redacted.push_str(&text[at..start.max(at)]);
        redacted.push_str(&format!("[auto-redacted: {}]", finding.rule));
        at = end.max(at);
    }
    redacted.push_str(&text[at..]);
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: EventKind, actor: Actor) -> Event {
        Event {
            time: Timestamp {
                millis: 1_800_000_000_000,
                tz_offset_minutes: -300,
            },
            actor,
            kind,
            findings: Vec::new(),
        }
    }

    #[test]
    fn events_round_trip() {
        let agent = Actor::Agent(Agent {
            name: "Builder".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            harness: "claude-code".to_owned(),
            session: "ses_1".to_owned(),
        });
        let person = Actor::Person {
            name: "Mohammad".to_owned(),
            email: "m@example.com".to_owned(),
        };
        let kinds = [
            EventKind::Marker {
                label: "turn".to_owned(),
            },
            EventKind::Prompt {
                text: "Fix the parser".to_owned(),
            },
            EventKind::ToolCall {
                tool: "Edit".to_owned(),
                input: "{\"file_path\":\"src/lib.rs\"}".to_owned(),
            },
            EventKind::Edit {
                before: ObjectId::from_bytes([1; 32]),
                after: ObjectId::from_bytes([2; 32]),
            },
            EventKind::Reply {
                text: "Done.".to_owned(),
            },
            EventKind::Summary {
                text: "Parser handles empty input".to_owned(),
            },
            EventKind::Redaction {
                event: 1,
                statement: "butter redaction v1\n".to_owned(),
            },
            EventKind::Unredaction {
                event: 2,
                statement: "butter unredaction v1\n".to_owned(),
            },
        ];
        for (index, kind) in kinds.into_iter().enumerate() {
            let actor = if index == 1 {
                person.clone()
            } else {
                agent.clone()
            };
            let mut event = event(kind, actor);
            if let Some(len) = event.kind.text().map(str::len) {
                event.findings.push(Finding {
                    rule: "rule".to_owned(),
                    start: 0,
                    end: len.min(3) as u32,
                });
            }
            assert_eq!(Event::decode(&event.encode()).unwrap(), event);
        }
    }

    #[test]
    fn redacting_handles_unsorted_overlapping_and_split_findings() {
        let mut event = event(
            EventKind::Prompt {
                text: "a SECRET b TOKENX c é".to_owned(),
            },
            Actor::Person {
                name: String::new(),
                email: String::new(),
            },
        );
        let finding = |rule: &str, start: u32, end: u32| Finding {
            rule: rule.to_owned(),
            start,
            end,
        };
        event.findings = vec![
            finding("t", 11, 17),
            finding("s", 2, 8),
            finding("s2", 4, 10),
        ];
        let redacted = event.redacted_with(&event.findings);
        assert!(redacted.findings.is_empty());
        assert_eq!(
            redacted.kind.text(),
            Some("a [auto-redacted: s] [auto-redacted: t] c é")
        );
        // A range that starts inside "é" widens to cover it.
        let split = event.redacted_with(&[finding("e", 21, 22)]);
        assert_eq!(
            split.kind.text(),
            Some("a SECRET b TOKENX c [auto-redacted: e]")
        );
    }

    #[test]
    fn rejects_unknown_event_kinds_and_trailing_bytes() {
        let marker = event(
            EventKind::Marker {
                label: String::new(),
            },
            Actor::Person {
                name: String::new(),
                email: String::new(),
            },
        );
        let mut body = marker.encode();
        // The kind tag follows the version, the timestamp, the actor tag, and
        // two empty strings.
        let tag = 1 + 10 + 1 + 2;
        assert_eq!(body[tag], 5);
        body[tag] = 99;
        assert!(Event::decode(&body).is_err());

        let mut longer = marker.encode();
        longer.push(0);
        assert!(Event::decode(&longer).is_err());
    }
}
