//! The questionnaire `butter setup` asks in a terminal.
//!
//! It's built the way Bubble Tea apps are: a model of the answers so far,
//! an `update` that changes it for each key pressed, and a `view` that
//! draws it, in the lines below the prompt rather than taking over the
//! screen.

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Frame, TerminalOptions, Viewport};

use super::install::{Env, Shell};
use super::{Current, Plan, check_email, check_name};
use crate::commands::hook::Harness;

/// butter's color, a warm yellow.
const ACCENT: Color = Color::Indexed(221);
const DIM: Color = Color::DarkGray;

/// The most rows a list shows at once; longer ones scroll.
const MAX_ROWS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Name,
    Email,
    Harnesses,
    Shells,
    Key,
    Review,
}

/// One row of a list to choose several from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row<T> {
    item: T,
    /// What's known about it here, such as "found here".
    note: &'static str,
    /// Set up already, so there's nothing to choose.
    done: bool,
    chosen: bool,
}

/// A choice of sign-in key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyChoice {
    label: String,
    /// What to set `[sync] key` to; `None` leaves it as it is.
    value: Option<String>,
}

/// The answers so far, and where the questionnaire is.
#[derive(Debug, Clone)]
pub(super) struct Model {
    step: Step,
    name: String,
    email: String,
    harnesses: Vec<Row<Harness>>,
    harness_cursor: usize,
    shells: Vec<Row<Shell>>,
    shell_cursor: usize,
    keys: Vec<KeyChoice>,
    key: usize,
    current: Current,
    error: Option<&'static str>,
    /// `Some(true)` once the plan is accepted, `Some(false)` if setup was
    /// left.
    finished: Option<bool>,
}

impl Model {
    pub(super) fn new(current: &Current) -> Model {
        let harnesses = current
            .harnesses
            .iter()
            .map(|(harness, found, installed)| Row {
                item: *harness,
                note: match (installed, found) {
                    (true, _) => "set up already",
                    (false, true) => "found here",
                    (false, false) => "not found",
                },
                done: *installed,
                // Harnesses found here are chosen, unless they're set up.
                chosen: *found && !*installed,
            })
            .collect();
        // Shells used here, or the login shell; the login shell is chosen.
        let shells = current
            .shells
            .iter()
            .filter(|(_, found, _, login)| *found || *login)
            .map(|(shell, _, installed, login)| Row {
                item: *shell,
                note: match (installed, login) {
                    (true, _) => "set up already",
                    (false, true) => "your login shell",
                    (false, false) => "found here",
                },
                done: *installed,
                chosen: *login && !*installed,
            })
            .collect();
        let mut keys = vec![KeyChoice {
            label: match &current.key {
                Some(key) => format!("Keep {key}"),
                None => "Let butter pick: the agent's key, or ~/.ssh/id_ed25519".to_owned(),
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
            name: current.suggested_name.clone(),
            email: current.suggested_email.clone(),
            harnesses,
            harness_cursor: 0,
            shells,
            shell_cursor: 0,
            keys,
            key: 0,
            current: current.clone(),
            error: None,
            finished: None,
        }
    }

    /// The steps asked, in order; a list with nothing in it isn't asked
    /// about.
    fn steps(&self) -> Vec<Step> {
        let mut steps = vec![Step::Name, Step::Email, Step::Harnesses];
        if !self.shells.is_empty() {
            steps.push(Step::Shells);
        }
        if self.keys.len() > 1 {
            steps.push(Step::Key);
        }
        steps.push(Step::Review);
        steps
    }

    /// How many lines the tallest step takes, so the questionnaire never
    /// cuts one off.
    pub(super) fn height(&self) -> u16 {
        let list = |rows: usize| rows.min(MAX_ROWS);
        let review = 2 * (2 + self.harnesses.len() + self.shells.len());
        let body = [
            list(self.harnesses.len()),
            list(self.shells.len()),
            list(self.keys.len()),
            review,
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        // The title, a blank, the question, a two-line hint, a blank, the
        // body, an error, and the help.
        (body + 9) as u16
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

    /// What the answers so far would change: what's different from
    /// butter's config, even if it came from Git's.
    pub(super) fn plan(&self) -> Plan {
        let changed = |answer: &str, now: &Option<String>| {
            let answer = answer.trim();
            (!answer.is_empty() && Some(answer) != now.as_deref()).then(|| answer.to_owned())
        };
        Plan {
            name: changed(&self.name, &self.current.name),
            email: changed(&self.email, &self.current.email),
            harnesses: chosen(&self.harnesses),
            shells: chosen(&self.shells),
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
            (KeyCode::Esc, Step::Name) => self.finished = Some(false),
            (KeyCode::Esc | KeyCode::BackTab, _) => self.move_by(-1),
            (KeyCode::Enter | KeyCode::Tab, Step::Name) => match check_name(&self.name) {
                Some(problem) => self.error = Some(problem),
                None => self.move_by(1),
            },
            (KeyCode::Enter | KeyCode::Tab, Step::Email) => match check_email(&self.email) {
                Some(problem) => self.error = Some(problem),
                None => self.move_by(1),
            },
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
            (code, Step::Harnesses) => choose(code, &mut self.harnesses, &mut self.harness_cursor),
            (code, Step::Shells) => choose(code, &mut self.shells, &mut self.shell_cursor),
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
                    Style::new()
                        .fg(Color::Black)
                        .bg(ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    (0..steps.len())
                        .map(|n| if n <= at { "●" } else { "○" })
                        .collect::<Vec<_>>()
                        .join(" "),
                    Style::new().fg(ACCENT),
                ),
            ]),
            Line::raw(""),
        ];
        let question = |lines: &mut Vec<Line>, title: &str, hint: &str| {
            lines.push(Line::styled(
                title.to_owned(),
                Style::new().add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::styled(hint.to_owned(), Style::new().fg(DIM)));
            lines.push(Line::raw(""));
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
                question(
                    &mut lines,
                    "What's your name?",
                    "It goes in the commits you make.",
                );
                lines.push(input(&self.name));
                "enter next · esc quit"
            }
            Step::Email => {
                question(
                    &mut lines,
                    "What's your email address?",
                    "It goes in your commits, next to your name.",
                );
                lines.push(input(&self.email));
                "enter next · esc back"
            }
            Step::Harnesses => {
                question(
                    &mut lines,
                    "Which agent harnesses should record their sessions?",
                    "butter adds its hooks or plugin to each, so their prompts, tool calls, and \
                     edits go in your changes' timelines.",
                );
                rows(
                    &mut lines,
                    &self.harnesses,
                    self.harness_cursor,
                    Harness::name,
                );
                "↑↓ move · space choose · enter next · esc back"
            }
            Step::Shells => {
                question(
                    &mut lines,
                    "Which shells should get butter's integration and completions?",
                    "So `butter w cd` changes directory, and butter's commands complete.",
                );
                rows(&mut lines, &self.shells, self.shell_cursor, Shell::name);
                "↑↓ move · space choose · enter next · esc back"
            }
            Step::Key => {
                question(
                    &mut lines,
                    "Which SSH key do you sign in to hosts with?",
                    "These are the keys in your SSH agent, such as 1Password's.",
                );
                let start = window(self.key, self.keys.len());
                for (n, choice) in self.keys.iter().enumerate().skip(start).take(MAX_ROWS) {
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
                    question(
                        &mut lines,
                        "Everything's set up already.",
                        "Press enter to leave it as it is.",
                    );
                } else {
                    question(
                        &mut lines,
                        "butter setup will:",
                        "Each file it changes is backed up next to it first.",
                    );
                    // Each step takes two lines; on a short terminal, what
                    // doesn't fit is counted rather than cut off.
                    let room = (area.height as usize).saturating_sub(lines.len() + 1) / 2;
                    let shown = if steps.len() > room {
                        room.saturating_sub(1)
                    } else {
                        steps.len()
                    };
                    let hidden = steps.len() - shown;
                    for (step, file) in steps.into_iter().take(shown) {
                        lines.push(Line::from(vec![
                            Span::styled("  • ", Style::new().fg(ACCENT)),
                            Span::raw(step),
                        ]));
                        lines.push(Line::styled(format!("    {file}"), Style::new().fg(DIM)));
                    }
                    if hidden > 0 {
                        lines.push(Line::styled(
                            format!("  … and {hidden} more; make the terminal taller to see them"),
                            Style::new().fg(DIM),
                        ));
                    }
                }
                "enter go ahead · esc back · ctrl+c quit"
            }
        };
        if let Some(error) = self.error {
            lines.push(Line::raw(""));
            lines.push(Line::styled(error, Style::new().fg(Color::Red)));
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

/// What's chosen in `rows` that isn't set up already.
fn chosen<T: Copy>(rows: &[Row<T>]) -> Vec<T> {
    rows.iter()
        .filter(|row| row.chosen && !row.done)
        .map(|row| row.item)
        .collect()
}

/// Moves through, or chooses in, a list of rows.
fn choose<T>(code: KeyCode, rows: &mut [Row<T>], cursor: &mut usize) {
    match code {
        KeyCode::Up | KeyCode::Char('k') => *cursor = cursor.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => *cursor = (*cursor + 1).min(rows.len() - 1),
        KeyCode::Char(' ') | KeyCode::Char('x') => {
            let row = &mut rows[*cursor];
            if !row.done {
                row.chosen = !row.chosen;
            }
        }
        _ => {}
    }
}

/// The first row shown of `len`, so the one at `cursor` is in view.
fn window(cursor: usize, len: usize) -> usize {
    if len <= MAX_ROWS {
        0
    } else {
        cursor.saturating_sub(MAX_ROWS / 2).min(len - MAX_ROWS)
    }
}

/// Draws a list of rows to choose several from.
fn rows<T: Copy>(
    lines: &mut Vec<Line>,
    rows: &[Row<T>],
    cursor: usize,
    name: impl Fn(T) -> &'static str,
) {
    let start = window(cursor, rows.len());
    for (n, row) in rows.iter().enumerate().skip(start).take(MAX_ROWS) {
        let pointer = if n == cursor { "› " } else { "  " };
        // What's set up already shows as chosen, dimmed: there's nothing
        // to undo by unchoosing it.
        let mark = if row.chosen || row.done { "◉" } else { "○" };
        let style = match (row.done, n == cursor) {
            (true, _) => Style::new().fg(DIM),
            (false, true) => Style::new().fg(ACCENT),
            (false, false) => Style::new(),
        };
        lines.push(Line::from(vec![
            Span::styled(pointer, Style::new().fg(ACCENT)),
            Span::styled(format!("{mark} {:<12}", name(row.item)), style),
            Span::styled(row.note, Style::new().fg(DIM)),
        ]));
    }
}

/// Asks the questions, and returns what to change, or `None` if setup was
/// left.
pub(super) fn ask(env: &Env, current: &Current) -> Result<Option<Plan>> {
    let mut model = Model::new(current);
    let rows = ratatui::crossterm::terminal::size()
        .map(|(_, rows)| rows)
        .unwrap_or(24);
    let height = model.height().min(rows.saturating_sub(1)).max(8);
    let started = ratatui::try_init_with_options(TerminalOptions {
        viewport: Viewport::Inline(height),
    });
    let mut terminal = match started {
        Ok(terminal) => terminal,
        Err(err) => {
            // It may have turned raw mode on before it failed.
            let _ = ratatui::crossterm::terminal::disable_raw_mode();
            return Err(err.into());
        }
    };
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
    let _ = terminal.show_cursor();
    ratatui::crossterm::terminal::disable_raw_mode()?;
    result
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::ssh::AgentKey;

    fn press(model: &mut Model, code: KeyCode) {
        model.update(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[cfg(unix)]
    fn type_text(model: &mut Model, text: &str) {
        for c in text.chars() {
            press(model, KeyCode::Char(c));
        }
    }

    fn current() -> Current {
        Current {
            name: None,
            email: None,
            suggested_name: String::new(),
            suggested_email: String::new(),
            harnesses: vec![
                (Harness::ClaudeCode, true, false),
                (Harness::Codex, true, true),
                (Harness::Opencode, false, false),
                (Harness::Pi, false, false),
            ],
            shells: vec![
                (Shell::Bash, true, true, false),
                (Shell::Zsh, true, false, true),
                (Shell::Fish, false, false, false),
                (Shell::Nu, true, false, false),
            ],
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
            nu_dir: home.join(".config/nushell"),
            path: Vec::new(),
            home,
        }
    }

    fn screen(model: &Model) -> String {
        let mut terminal = Terminal::new(TestBackend::new(90, model.height())).unwrap();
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
    // The plan shows Unix paths.
    #[cfg(unix)]
    fn answering_every_question_makes_a_plan() {
        let mut model = Model::new(&current());
        assert!(screen(&model).contains("What's your name?"));
        // A name is needed.
        press(&mut model, KeyCode::Enter);
        assert!(screen(&model).contains("can't be empty"));
        type_text(&mut model, "Essam");
        press(&mut model, KeyCode::Enter);
        type_text(&mut model, "essam");
        press(&mut model, KeyCode::Enter);
        assert!(screen(&model).contains("doesn't look like an email"));
        type_text(&mut model, "@example.com");
        press(&mut model, KeyCode::Enter);

        // Claude Code is found and not set up, so it's chosen; Codex is set
        // up already, so it shows chosen, dimmed, and can't be unchosen.
        let shown = screen(&model);
        assert!(shown.contains("◉ Claude Code"), "{shown}");
        assert!(
            shown.contains("◉ Codex") && shown.contains("set up already"),
            "{shown}"
        );
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Char(' '));
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Char(' '));
        press(&mut model, KeyCode::Enter);

        // Shells used here: bash is set up, zsh is the login shell, and nu
        // is found; fish isn't, so it isn't offered. Choose nu too.
        let shown = screen(&model);
        assert!(
            shown.contains("◉ zsh") && shown.contains("your login shell"),
            "{shown}"
        );
        assert!(!shown.contains("fish"), "{shown}");
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Down);
        press(&mut model, KeyCode::Char(' '));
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
        assert!(!review.contains("Codex"), "{review}");
        press(&mut model, KeyCode::Enter);
        assert_eq!(model.finished, Some(true));
        assert_eq!(
            model.plan(),
            Plan {
                name: Some("Essam".to_owned()),
                email: Some("essam@example.com".to_owned()),
                harnesses: vec![Harness::ClaudeCode, Harness::Pi],
                shells: vec![Shell::Zsh, Shell::Nu],
                key: Some("SHA256:one".to_owned()),
            }
        );
    }

    #[test]
    fn a_name_from_git_is_saved_when_accepted() {
        let mut current = current();
        current.suggested_name = "Mohammad".to_owned();
        current.suggested_email = "mohammad@example.com".to_owned();
        let mut model = Model::new(&current);
        press(&mut model, KeyCode::Enter);
        press(&mut model, KeyCode::Enter);
        let plan = model.plan();
        assert_eq!(plan.name.as_deref(), Some("Mohammad"));
        assert_eq!(plan.email.as_deref(), Some("mohammad@example.com"));
    }

    #[test]
    fn answers_already_set_change_nothing_and_esc_goes_back_or_leaves() {
        let mut current = current();
        current.name = Some("Mohammad".to_owned());
        current.email = Some("mohammad@example.com".to_owned());
        current.suggested_name = "Mohammad".to_owned();
        current.suggested_email = "mohammad@example.com".to_owned();
        current.harnesses = vec![(Harness::ClaudeCode, true, true)];
        current.shells.clear();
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

    #[test]
    // The plan shows Unix paths.
    #[cfg(unix)]
    fn many_keys_scroll_and_a_full_review_fits() {
        let mut current = current();
        current.agent_keys = (0..20)
            .map(|n| AgentKey {
                fingerprint: format!("SHA256:key{n}"),
                comment: String::new(),
            })
            .collect();
        let mut model = Model::new(&current);
        type_text(&mut model, "Essam");
        press(&mut model, KeyCode::Enter);
        type_text(&mut model, "essam@example.com");
        for _ in 0..3 {
            press(&mut model, KeyCode::Enter);
        }
        assert_eq!(model.step, Step::Key);
        for _ in 0..15 {
            press(&mut model, KeyCode::Down);
        }
        let shown = screen(&model);
        assert!(shown.contains("› SHA256:key14"), "{shown}");
        assert!(!shown.contains("SHA256:key0\n"), "{shown}");

        // Every harness and shell chosen still fits.
        for row in &mut model.harnesses {
            row.chosen = true;
        }
        for row in &mut model.shells {
            row.chosen = true;
        }
        press(&mut model, KeyCode::Enter);
        let review = screen(&model);
        assert!(review.contains("enter go ahead"), "{review}");
        // On a short terminal, the rest are counted.
        let mut terminal = Terminal::new(TestBackend::new(90, 14)).unwrap();
        terminal.draw(|frame| model.view(frame, &env())).unwrap();
        let short: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(short.contains("more; make the terminal taller"), "{short}");
        assert!(
            review.contains("for nu\n    ~/.config/nushell/autoload/butter.nu"),
            "{review}"
        );
    }
}
