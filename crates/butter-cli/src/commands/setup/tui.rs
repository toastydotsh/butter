//! The questionnaire `butter setup` asks in a terminal.
//!
//! It's built the way Bubble Tea apps are: a model of the answers so far,
//! an `update` that changes it for each key pressed, and a `view` that
//! draws it, in a few lines below the prompt rather than taking over the
//! screen.

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Frame, TerminalOptions, Viewport};

use super::install::{Env, Shell};
use super::{Current, Plan};
use crate::commands::hook::Harness;

/// butter's color, a warm yellow.
const ACCENT: Color = Color::Indexed(221);
const DIM: Color = Color::DarkGray;

/// How many lines the questionnaire takes.
const HEIGHT: u16 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Name,
    Email,
    Harnesses,
    Shell,
    Key,
    Review,
}

/// A choice of sign-in key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyChoice {
    label: String,
    /// What to set `[sync] key` to; `None` leaves it as it is.
    value: Option<String>,
}

/// A harness to choose, and what's known about it here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HarnessRow {
    harness: Harness,
    found: bool,
    installed: bool,
    chosen: bool,
}

/// The answers so far, and where the questionnaire is.
#[derive(Debug, Clone)]
pub(super) struct Model {
    step: Step,
    name: String,
    email: String,
    harnesses: Vec<HarnessRow>,
    cursor: usize,
    shell: Option<(Shell, bool)>,
    add_shell: bool,
    keys: Vec<KeyChoice>,
    key: usize,
    current: Current,
    error: Option<String>,
    /// `Some(true)` once the plan is accepted, `Some(false)` if setup was
    /// left.
    finished: Option<bool>,
}

impl Model {
    pub(super) fn new(current: &Current) -> Model {
        let harnesses = current
            .harnesses
            .iter()
            .map(|(harness, found, installed)| HarnessRow {
                harness: *harness,
                found: *found,
                installed: *installed,
                // Harnesses found here are chosen, unless they're set up.
                chosen: *found && !*installed,
            })
            .collect();
        let mut keys = vec![KeyChoice {
            label: match &current.key {
                Some(key) => format!("Keep {key}"),
                None => "Let butter choose, from the agent or ~/.ssh/id_ed25519".to_owned(),
            },
            value: None,
        }];
        for key in &current.agent_keys {
            if current.key.as_deref() == Some(key.fingerprint.as_str()) {
                continue;
            }
            keys.push(KeyChoice {
                label: format!("{} {}", key.fingerprint, key.comment)
                    .trim_end()
                    .to_owned(),
                value: Some(key.fingerprint.clone()),
            });
        }
        Model {
            step: Step::Name,
            name: current.name.clone(),
            email: current.email.clone(),
            harnesses,
            cursor: 0,
            shell: current.shell,
            add_shell: current.shell.is_some_and(|(_, installed)| !installed),
            keys,
            key: 0,
            current: current.clone(),
            error: None,
            finished: None,
        }
    }

    /// The steps asked, in order; a shell butter can't set up, or a choice
    /// of key with nothing to choose, isn't asked about.
    fn steps(&self) -> Vec<Step> {
        let mut steps = vec![Step::Name, Step::Email, Step::Harnesses];
        if self.shell.is_some() {
            steps.push(Step::Shell);
        }
        if self.keys.len() > 1 {
            steps.push(Step::Key);
        }
        steps.push(Step::Review);
        steps
    }

    fn move_by(&mut self, offset: isize) {
        let steps = self.steps();
        let index = steps
            .iter()
            .position(|step| *step == self.step)
            .unwrap_or(0) as isize;
        let next = (index + offset).clamp(0, steps.len() as isize - 1) as usize;
        self.step = steps[next];
        self.error = None;
    }

    /// What the answers so far would change.
    pub(super) fn plan(&self) -> Plan {
        let changed = |answer: &str, now: &str| {
            let answer = answer.trim();
            (!answer.is_empty() && answer != now).then(|| answer.to_owned())
        };
        Plan {
            name: changed(&self.name, &self.current.name),
            email: changed(&self.email, &self.current.email),
            harnesses: self
                .harnesses
                .iter()
                .filter(|row| row.chosen)
                .map(|row| row.harness)
                .collect(),
            shell: self
                .shell
                .filter(|_| self.add_shell)
                .map(|(shell, _)| shell),
            key: self.keys[self.key].value.clone(),
        }
    }

    /// Changes the model for one key pressed.
    pub(super) fn update(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.finished = Some(false);
            return;
        }
        match (key.code, self.step) {
            (KeyCode::Esc | KeyCode::BackTab, Step::Name) if key.code == KeyCode::Esc => {
                self.finished = Some(false);
            }
            (KeyCode::Esc | KeyCode::BackTab, _) => self.move_by(-1),
            (KeyCode::Enter | KeyCode::Tab, Step::Name) => {
                if self.name.trim().is_empty() {
                    self.error = Some("Your name goes in every commit you make.".to_owned());
                } else {
                    self.move_by(1);
                }
            }
            (KeyCode::Enter | KeyCode::Tab, Step::Email) => {
                if !self.email.contains('@') {
                    self.error = Some("That doesn't look like an email address.".to_owned());
                } else {
                    self.move_by(1);
                }
            }
            (KeyCode::Enter, Step::Review) => self.finished = Some(true),
            (KeyCode::Enter | KeyCode::Tab, _) => self.move_by(1),
            (code, Step::Name | Step::Email) => {
                let text = if self.step == Step::Name {
                    &mut self.name
                } else {
                    &mut self.email
                };
                match code {
                    KeyCode::Char('u') if ctrl => text.clear(),
                    KeyCode::Char('w') if ctrl => {
                        let kept = text.trim_end().rfind(' ').map_or(0, |space| space + 1);
                        text.truncate(kept);
                    }
                    KeyCode::Char(c) if !ctrl => {
                        text.push(c);
                        self.error = None;
                    }
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    _ => {}
                }
            }
            (KeyCode::Up | KeyCode::Char('k'), Step::Harnesses) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (KeyCode::Down | KeyCode::Char('j'), Step::Harnesses) => {
                self.cursor = (self.cursor + 1).min(self.harnesses.len() - 1);
            }
            (KeyCode::Char(' ') | KeyCode::Char('x'), Step::Harnesses) => {
                let row = &mut self.harnesses[self.cursor];
                row.chosen = !row.chosen;
            }
            (KeyCode::Char('y') | KeyCode::Left, Step::Shell) => self.add_shell = true,
            (KeyCode::Char('n') | KeyCode::Right, Step::Shell) => self.add_shell = false,
            (KeyCode::Char(' '), Step::Shell) => self.add_shell = !self.add_shell,
            (KeyCode::Up | KeyCode::Char('k'), Step::Key) => self.key = self.key.saturating_sub(1),
            (KeyCode::Down | KeyCode::Char('j'), Step::Key) => {
                self.key = (self.key + 1).min(self.keys.len() - 1);
            }
            _ => {}
        }
    }

    /// Draws the model.
    pub(super) fn view(&self, frame: &mut Frame, env: &Env) {
        let area = frame.area();
        let steps = self.steps();
        let at = steps
            .iter()
            .position(|step| *step == self.step)
            .unwrap_or(0);
        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    " butter setup ",
                    Style::new().fg(Color::Black).bg(ACCENT).bold(),
                ),
                Span::raw("  "),
                Span::styled(
                    steps
                        .iter()
                        .enumerate()
                        .map(|(n, _)| if n <= at { "●" } else { "○" })
                        .collect::<Vec<_>>()
                        .join(" "),
                    Style::new().fg(ACCENT),
                ),
            ]),
            Line::raw(""),
        ];
        let question = |title: &str, hint: &str| {
            vec![
                Line::styled(title.to_owned(), Style::new().bold()),
                Line::styled(hint.to_owned(), Style::new().fg(DIM)),
                Line::raw(""),
            ]
        };
        let input = |text: &str| {
            Line::from(vec![
                Span::styled("> ", Style::new().fg(ACCENT)),
                Span::raw(text.to_owned()),
                Span::styled("█", Style::new().fg(ACCENT)),
            ])
        };
        let help = match self.step {
            Step::Name => {
                lines.extend(question(
                    "What's your name?",
                    "It goes in the commits you make.",
                ));
                lines.push(input(&self.name));
                "enter next · esc quit"
            }
            Step::Email => {
                lines.extend(question(
                    "What's your email address?",
                    "It goes in your commits, next to your name.",
                ));
                lines.push(input(&self.email));
                "enter next · esc back"
            }
            Step::Harnesses => {
                lines.extend(question(
                    "Which agent harnesses should record their sessions?",
                    "butter adds its hooks or plugin to each, so their prompts, tool calls, and \
                     edits go in your changes' timelines.",
                ));
                for (n, row) in self.harnesses.iter().enumerate() {
                    let pointer = if n == self.cursor { "› " } else { "  " };
                    let mark = if row.chosen { "◉" } else { "○" };
                    let note = match (row.installed, row.found) {
                        (true, _) => "set up already",
                        (false, true) => "found here",
                        (false, false) => "not found",
                    };
                    let style = if n == self.cursor {
                        Style::new().fg(ACCENT)
                    } else {
                        Style::new()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(pointer, Style::new().fg(ACCENT)),
                        Span::styled(format!("{mark} {:<12}", row.harness.name()), style),
                        Span::styled(note, Style::new().fg(DIM)),
                    ]));
                }
                "↑↓ move · space choose · enter next · esc back"
            }
            Step::Shell => {
                let (shell, installed) = self.shell.expect("asked only with a shell");
                let hint = if installed {
                    format!("It's in your {} startup already.", shell.name())
                } else {
                    format!(
                        "So `butter w cd` changes directory, and commands complete, in {}.",
                        shell.name()
                    )
                };
                lines.extend(question("Add shell integration and completions?", &hint));
                let choice = |label: &str, chosen: bool| {
                    if chosen {
                        Span::styled(
                            format!(" {label} "),
                            Style::new().fg(Color::Black).bg(ACCENT).bold(),
                        )
                    } else {
                        Span::styled(format!(" {label} "), Style::new().fg(DIM))
                    }
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    choice("Yes", self.add_shell),
                    Span::raw("  "),
                    choice("No", !self.add_shell),
                ]));
                "←→ or y/n choose · enter next · esc back"
            }
            Step::Key => {
                lines.extend(question(
                    "Which SSH key do you sign in to hosts with?",
                    "These are the keys in your SSH agent, such as 1Password's.",
                ));
                for (n, choice) in self.keys.iter().enumerate() {
                    let (pointer, style) = if n == self.key {
                        ("› ", Style::new().fg(ACCENT))
                    } else {
                        ("  ", Style::new())
                    };
                    lines.push(Line::from(vec![
                        Span::styled(pointer, Style::new().fg(ACCENT)),
                        Span::styled(choice.label.clone(), style),
                    ]));
                }
                "↑↓ move · enter next · esc back"
            }
            Step::Review => {
                let steps = self.plan().steps(env);
                if steps.is_empty() {
                    lines.extend(question(
                        "Everything's set up already.",
                        "Press enter to leave it as it is.",
                    ));
                } else {
                    lines.extend(question(
                        "butter setup will:",
                        "Files it changes are kept beside them first.",
                    ));
                    for (step, file) in steps {
                        lines.push(Line::from(vec![
                            Span::styled("  • ", Style::new().fg(ACCENT)),
                            Span::raw(step),
                        ]));
                        lines.push(Line::styled(format!("    {file}"), Style::new().fg(DIM)));
                    }
                }
                "enter go ahead · esc back · ctrl+c quit"
            }
        };
        if let Some(error) = &self.error {
            lines.push(Line::raw(""));
            lines.push(Line::styled(error.clone(), Style::new().fg(Color::Red)));
        }
        let body = Rect {
            height: area.height.saturating_sub(1),
            ..area
        };
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
        let footer = Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1.min(area.height),
            ..area
        };
        frame.render_widget(
            Paragraph::new(Line::styled(
                help,
                Style::new().fg(DIM).add_modifier(Modifier::ITALIC),
            )),
            footer,
        );
    }
}

/// Asks the questions, and returns what to change, or `None` if setup was
/// left.
pub(super) fn ask(env: &Env, current: &Current) -> Result<Option<Plan>> {
    let mut terminal = ratatui::try_init_with_options(TerminalOptions {
        viewport: Viewport::Inline(HEIGHT),
    })?;
    let mut model = Model::new(current);
    let result = (|| -> Result<Option<Plan>> {
        loop {
            terminal.draw(|frame| model.view(frame, env))?;
            if let Event::Key(key) = event::read()? {
                model.update(key);
            }
            match model.finished {
                Some(true) => return Ok(Some(model.plan())),
                Some(false) => return Ok(None),
                None => {}
            }
        }
    })();
    // The questions go, leaving the prompt and what setup says after.
    let _ = terminal.clear();
    ratatui::try_restore()?;
    result
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEventState;

    use super::*;
    use crate::ssh::AgentKey;

    fn press(model: &mut Model, code: KeyCode) {
        model.update(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
    }

    fn type_text(model: &mut Model, text: &str) {
        for c in text.chars() {
            press(model, KeyCode::Char(c));
        }
    }

    fn current() -> Current {
        Current {
            name: String::new(),
            email: String::new(),
            harnesses: vec![
                (Harness::ClaudeCode, true, false),
                (Harness::Codex, true, true),
                (Harness::Opencode, false, false),
                (Harness::Pi, false, false),
            ],
            shell: Some((Shell::Zsh, false)),
            key: None,
            agent_keys: vec![
                AgentKey {
                    fingerprint: "SHA256:one".to_owned(),
                    comment: "work".to_owned(),
                },
                AgentKey {
                    fingerprint: "SHA256:two".to_owned(),
                    comment: "home".to_owned(),
                },
            ],
        }
    }

    fn env() -> Env {
        let home = std::path::PathBuf::from("/home/essam");
        Env {
            config_home: home.join(".config"),
            butter_config: home.join(".config/butter/butter.toml"),
            claude_dir: home.join(".claude"),
            codex_dir: home.join(".codex"),
            zsh_dir: home.clone(),
            path: Vec::new(),
            home,
        }
    }

    fn screen(model: &Model) -> String {
        let mut terminal = Terminal::new(TestBackend::new(90, HEIGHT)).unwrap();
        terminal.draw(|frame| model.view(frame, &env())).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn answering_every_question_makes_a_plan() {
        let mut model = Model::new(&current());
        assert!(screen(&model).contains("What's your name?"));
        // A name is needed.
        press(&mut model, KeyCode::Enter);
        assert!(screen(&model).contains("goes in every commit"));
        type_text(&mut model, "Essam");
        press(&mut model, KeyCode::Enter);
        type_text(&mut model, "essam");
        press(&mut model, KeyCode::Enter);
        assert!(screen(&model).contains("doesn't look like an email"));
        type_text(&mut model, "@example.com");
        press(&mut model, KeyCode::Enter);

        // Claude Code is found and not set up, so it's chosen; Codex is set
        // up already. Choose Pi too.
        let shown = screen(&model);
        assert!(shown.contains("◉ Claude Code"), "{shown}");
        assert!(
            shown.contains("○ Codex") && shown.contains("set up already"),
            "{shown}"
        );
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Char(' '));
        press(&mut model, KeyCode::Enter);

        assert!(screen(&model).contains("Add shell integration and completions?"));
        press(&mut model, KeyCode::Enter);
        assert!(screen(&model).contains("SHA256:two home"));
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Enter);

        let review = screen(&model);
        assert!(
            review.contains("Set your name to Essam and email to essam@example.com"),
            "{review}"
        );
        assert!(
            review.contains("Add butter's hooks to Claude Code\n    ~/.claude/settings.json"),
            "{review}"
        );
        assert!(review.contains("Add butter's plugin to Pi"), "{review}");
        assert!(
            review.contains("completions for zsh\n    ~/.zshrc"),
            "{review}"
        );
        press(&mut model, KeyCode::Enter);
        assert_eq!(model.finished, Some(true));
        assert_eq!(
            model.plan(),
            Plan {
                name: Some("Essam".to_owned()),
                email: Some("essam@example.com".to_owned()),
                harnesses: vec![Harness::ClaudeCode, Harness::Pi],
                shell: Some(Shell::Zsh),
                key: Some("SHA256:one".to_owned()),
            }
        );
    }

    #[test]
    fn answers_already_set_change_nothing_and_esc_goes_back_or_leaves() {
        let mut current = current();
        current.name = "Mohammad".to_owned();
        current.email = "mohammad@example.com".to_owned();
        current.harnesses = vec![(Harness::ClaudeCode, true, true)];
        current.shell = None;
        current.agent_keys.clear();
        let mut model = Model::new(&current);
        assert_eq!(
            model.steps(),
            [Step::Name, Step::Email, Step::Harnesses, Step::Review]
        );
        for _ in 0..3 {
            press(&mut model, KeyCode::Enter);
        }
        assert!(screen(&model).contains("Everything's set up already."));
        assert_eq!(model.plan(), Plan::default());
        press(&mut model, KeyCode::Esc);
        assert_eq!(model.step, Step::Harnesses);
        press(&mut model, KeyCode::Esc);
        press(&mut model, KeyCode::Esc);
        assert_eq!(model.finished, None);
        press(&mut model, KeyCode::Esc);
        assert_eq!(model.finished, Some(false));

        let mut model = Model::new(&current);
        model.update(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(model.finished, Some(false));
    }
}
