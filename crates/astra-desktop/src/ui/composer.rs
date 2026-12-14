use gpui::{Context, KeyDownEvent};

/// Stateful text buffer for the GPUI message composer.
/// Supports UTF-8 / Cyrillic typing (`key_char`), Backspace, Escape, Enter submission, and clipboard paste.
#[derive(Debug, Default, Clone)]
pub struct ComposerBuffer {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerKeyOutcome {
    Ignored,
    Changed,
    Submit(String),
}

impl ComposerBuffer {
    pub fn handle_key_down<V: 'static>(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<V>,
    ) -> ComposerKeyOutcome {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        // Cmd+V / Ctrl+V paste from native OS clipboard
        if (mods.platform || mods.control) && key.eq_ignore_ascii_case("v") {
            if let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let clean = clip.replace(['\r', '\n'], " ");
                if !clean.is_empty() {
                    self.text.push_str(&clean);
                    return ComposerKeyOutcome::Changed;
                }
            }
            return ComposerKeyOutcome::Ignored;
        }

        // Ignore other Cmd/Ctrl shortcuts
        if mods.platform || mods.control || mods.alt {
            return ComposerKeyOutcome::Ignored;
        }

        match key {
            "enter" if !mods.shift => {
                let submitted = self.text.trim().to_string();
                if submitted.is_empty() {
                    ComposerKeyOutcome::Ignored
                } else {
                    self.text.clear();
                    ComposerKeyOutcome::Submit(submitted)
                }
            }
            "backspace" => {
                if self.text.pop().is_some() {
                    ComposerKeyOutcome::Changed
                } else {
                    ComposerKeyOutcome::Ignored
                }
            }
            "escape" => {
                if !self.text.is_empty() {
                    self.text.clear();
                    ComposerKeyOutcome::Changed
                } else {
                    ComposerKeyOutcome::Ignored
                }
            }
            "space" => {
                self.text.push(' ');
                ComposerKeyOutcome::Changed
            }
            _ => {
                if let Some(ref ch) = event.keystroke.key_char
                    && !ch.is_empty()
                    && !ch.chars().all(char::is_control)
                {
                    self.text.push_str(ch);
                    return ComposerKeyOutcome::Changed;
                }
                ComposerKeyOutcome::Ignored
            }
        }
    }

    pub fn take_trimmed(&mut self) -> Option<String> {
        let trimmed = self.text.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            self.text.clear();
            Some(trimmed)
        }
    }
}
