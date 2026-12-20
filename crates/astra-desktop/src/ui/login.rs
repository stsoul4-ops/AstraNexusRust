use std::sync::Arc;

use gpui::{ClipboardItem, Context, KeyDownEvent, div, prelude::*, px, rgb};
use parking_lot::Mutex;
use qrcode::{Color as QrColor, QrCode};

use astra_core::auth::QrCancelGuard;

use crate::ui::prefs::is_ctrl_shortcut;
use crate::ui::theme::AstraTheme;

pub const REGISTER_AVATAR_CHOICES: [&str; 12] = [
    "🦊", "👾", "⚡", "🚀", "🐱", "🐺", "🛡️", "💎", "🔮", "👑", "🔥", "🎧",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTab {
    Password,
    Register,
    QrCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
    DisplayName,
    Username,
    Password,
    Totp,
}

#[derive(Debug, Clone)]
pub struct QrMatrixRender {
    pub size: usize,
    pub dark_modules: Vec<bool>,
}

impl QrMatrixRender {
    pub fn from_payload(payload: &str) -> Option<Self> {
        let code = QrCode::new(payload.as_bytes()).ok()?;
        let size = code.width();
        let mut dark_modules = Vec::with_capacity(size * size);
        for y in 0..size {
            for x in 0..size {
                dark_modules.push(code[(x, y)] == QrColor::Dark);
            }
        }
        Some(Self { size, dark_modules })
    }
}

pub struct LoginScreenState {
    pub tab: LoginTab,
    pub active_field: LoginField,
    pub display_name: String,
    pub register_avatar: String,
    pub username: String,
    pub password: String,
    pub totp_code: String,
    pub temp_token: Option<String>,
    pub requires_2fa: bool,
    pub submitting: bool,
    pub error_message: Option<String>,
    pub info_message: Option<String>,
    pub qr_loading: bool,
    pub qr_payload: Option<String>,
    pub qr_matrix: Option<QrMatrixRender>,
    pub qr_status_text: String,
    pub qr_cancel_guard: Option<Arc<Mutex<Option<QrCancelGuard>>>>,
}

impl Default for LoginScreenState {
    fn default() -> Self {
        Self {
            tab: LoginTab::Password,
            active_field: LoginField::Username,
            display_name: String::new(),
            register_avatar: "🦊".to_string(),
            username: String::new(),
            password: String::new(),
            totp_code: String::new(),
            temp_token: None,
            requires_2fa: false,
            submitting: false,
            error_message: None,
            info_message: None,
            qr_loading: false,
            qr_payload: None,
            qr_matrix: None,
            qr_status_text: "Нажмите «Обновить QR», чтобы сгенерировать код входа".to_string(),
            qr_cancel_guard: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKeyOutcome {
    Ignored,
    Changed,
    SubmitPassword,
    SubmitRegister,
}

impl LoginScreenState {
    pub fn cancel_qr(&mut self) {
        if let Some(guard_arc) = self.qr_cancel_guard.take()
            && let Some(mut g) = guard_arc.lock().take()
        {
            g.cancel();
        }
        self.qr_loading = false;
    }

    pub fn reset_2fa(&mut self) {
        self.requires_2fa = false;
        self.temp_token = None;
        self.totp_code.clear();
    }

    pub fn active_buffer_mut(&mut self) -> &mut String {
        match self.active_field {
            LoginField::DisplayName => &mut self.display_name,
            LoginField::Username => &mut self.username,
            LoginField::Password => &mut self.password,
            LoginField::Totp => &mut self.totp_code,
        }
    }

    pub fn cycle_field(&mut self) {
        self.active_field = match (self.tab, self.active_field, self.requires_2fa) {
            (LoginTab::Register, LoginField::DisplayName, _) => LoginField::Username,
            (LoginTab::Register, LoginField::Username, _) => LoginField::Password,
            (LoginTab::Register, LoginField::Password | LoginField::Totp, _) => {
                LoginField::DisplayName
            }
            (_, LoginField::DisplayName, _) => LoginField::Username,
            (_, LoginField::Username, _) => LoginField::Password,
            (_, LoginField::Password, true) => LoginField::Totp,
            (_, LoginField::Password, false) => LoginField::Username,
            (_, LoginField::Totp, _) => LoginField::Username,
        };
    }

    pub fn handle_key_down<V: 'static>(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<V>,
    ) -> LoginKeyOutcome {
        let clip = if is_ctrl_shortcut(event, "v", 'м') {
            cx.read_from_clipboard().and_then(|item| item.text())
        } else {
            None
        };
        self.handle_key_down_with_clipboard(event, clip.as_deref())
    }

    pub fn handle_key_down_with_clipboard(
        &mut self,
        event: &KeyDownEvent,
        clipboard_text: Option<&str>,
    ) -> LoginKeyOutcome {
        if !matches!(self.tab, LoginTab::Password | LoginTab::Register) || self.submitting {
            return LoginKeyOutcome::Ignored;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if is_ctrl_shortcut(event, "v", 'м') {
            if let Some(clip) = clipboard_text {
                let mut clean = clip.replace(['\r', '\n'], "");
                if self.active_field == LoginField::Totp {
                    clean.retain(|c| !c.is_whitespace());
                }
                if !clean.is_empty() {
                    if self.tab == LoginTab::Password
                        && self.active_field == LoginField::Username
                        && self.requires_2fa
                    {
                        self.reset_2fa();
                    }
                    self.active_buffer_mut().push_str(&clean);
                    return LoginKeyOutcome::Changed;
                }
            }
            return LoginKeyOutcome::Ignored;
        }
        if mods.platform || mods.control || mods.alt {
            return LoginKeyOutcome::Ignored;
        }

        match key {
            "tab" => {
                self.cycle_field();
                LoginKeyOutcome::Changed
            }
            "enter" => match self.tab {
                LoginTab::Password => {
                    if self.active_field == LoginField::Username && self.password.is_empty() {
                        self.active_field = LoginField::Password;
                        return LoginKeyOutcome::Changed;
                    }
                    if self.active_field == LoginField::Password
                        && self.requires_2fa
                        && self.totp_code.trim().is_empty()
                    {
                        self.active_field = LoginField::Totp;
                        return LoginKeyOutcome::Changed;
                    }
                    LoginKeyOutcome::SubmitPassword
                }
                LoginTab::Register => {
                    if self.active_field == LoginField::DisplayName
                        && self.username.trim().is_empty()
                    {
                        self.active_field = LoginField::Username;
                        return LoginKeyOutcome::Changed;
                    }
                    if self.active_field == LoginField::Username && self.password.is_empty() {
                        self.active_field = LoginField::Password;
                        return LoginKeyOutcome::Changed;
                    }
                    LoginKeyOutcome::SubmitRegister
                }
                LoginTab::QrCode => LoginKeyOutcome::Ignored,
            },
            "backspace" => {
                if self.active_buffer_mut().pop().is_some() {
                    if self.tab == LoginTab::Password
                        && self.active_field == LoginField::Username
                        && self.requires_2fa
                    {
                        self.reset_2fa();
                    }
                    LoginKeyOutcome::Changed
                } else {
                    LoginKeyOutcome::Ignored
                }
            }
            "escape" => {
                if !self.active_buffer_mut().is_empty() {
                    self.active_buffer_mut().clear();
                    if self.tab == LoginTab::Password
                        && self.active_field == LoginField::Username
                        && self.requires_2fa
                    {
                        self.reset_2fa();
                    }
                    LoginKeyOutcome::Changed
                } else {
                    LoginKeyOutcome::Ignored
                }
            }
            "space" => {
                if matches!(
                    self.active_field,
                    LoginField::Password | LoginField::DisplayName
                ) {
                    self.active_buffer_mut().push(' ');
                    LoginKeyOutcome::Changed
                } else {
                    LoginKeyOutcome::Ignored
                }
            }
            _ => {
                if let Some(ref ch) = event.keystroke.key_char
                    && !ch.is_empty()
                    && !ch.chars().all(char::is_control)
                {
                    let to_insert: String = if self.active_field == LoginField::Totp {
                        ch.chars()
                            .filter(|c| !c.is_control() && !c.is_whitespace())
                            .collect()
                    } else {
                        ch.chars().filter(|c| !c.is_control()).collect()
                    };
                    if to_insert.is_empty() {
                        return LoginKeyOutcome::Ignored;
                    }
                    if self.tab == LoginTab::Password
                        && self.active_field == LoginField::Username
                        && self.requires_2fa
                    {
                        self.reset_2fa();
                    }
                    self.active_buffer_mut().push_str(&to_insert);
                    return LoginKeyOutcome::Changed;
                }
                LoginKeyOutcome::Ignored
            }
        }
    }
}

/// Renders the QR matrix directly as native GPU rectangles inside GPUI (zero HTML/PNG overhead).
pub fn render_qr_matrix_element(matrix: &QrMatrixRender) -> gpui::Div {
    let cell_px = if matrix.size <= 33 { 5.0 } else { 4.0 };
    let mut grid = div().p_3().rounded_xl().bg(rgb(0xffffff)).flex().flex_col();

    for y in 0..matrix.size {
        let mut row = div().flex().flex_row();
        for x in 0..matrix.size {
            let dark = matrix.dark_modules[y * matrix.size + x];
            row = row.child(div().size(px(cell_px)).bg(if dark {
                rgb(0x0b0e14)
            } else {
                rgb(0xffffff)
            }));
        }
        grid = grid.child(row);
    }
    grid
}

pub fn copy_text_to_clipboard<V: 'static>(text: &str, cx: &mut Context<V>) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
}

pub fn masked_password_display(password: &str, active: bool) -> String {
    if password.is_empty() {
        return if active {
            "▌".to_string()
        } else {
            "Введите пароль".to_string()
        };
    }
    let dots: String = std::iter::repeat_n('•', password.chars().count()).collect();
    if active { format!("{dots}▌") } else { dots }
}

pub fn field_border_color(active: bool) -> gpui::Rgba {
    if active {
        AstraTheme::accent_primary()
    } else {
        AstraTheme::border_subtle()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_key(mods: gpui::Modifiers, key: &str, key_char: Option<&str>) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: mods,
                key: key.into(),
                key_char: key_char.map(ToOwned::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    #[test]
    fn generates_qr_matrix_for_astra_qr_payload() {
        let m =
            QrMatrixRender::from_payload("astra-qr:qr_test_123:secret_abc_999").expect("qr matrix");
        assert!(m.size >= 21);
        assert_eq!(m.dark_modules.len(), m.size * m.size);
        assert!(m.dark_modules.iter().any(|&b| b));
    }

    #[test]
    fn register_tabs_cyrillic_paste_spaces_and_2fa_reset_behave_cleanly() {
        let mut st = LoginScreenState {
            tab: LoginTab::Register,
            active_field: LoginField::DisplayName,
            ..Default::default()
        };
        let none = gpui::Modifiers::none();
        let ctrl = gpui::Modifiers::control();

        // Display name allows spaces and Cyrillic Ctrl+м paste
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(none, "a", Some("Ольга")), None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(none, "space", Some(" ")), None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(ctrl, "м", Some("м")), Some("Петрова\n")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.display_name, "Ольга Петрова");

        // Enter advances DisplayName -> Username -> Password -> SubmitRegister
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(none, "enter", None), None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.active_field, LoginField::Username);
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(ctrl, "м", Some("м")), Some("olga77")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.username, "olga77");
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(none, "enter", None), None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.active_field, LoginField::Password);
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(ctrl, "v", None), Some("pass1234")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(none, "enter", None), None),
            LoginKeyOutcome::SubmitRegister
        );

        // Password login 2FA paste strips spaces and editing username clears stale 2FA/temp_token
        let mut login = LoginScreenState {
            tab: LoginTab::Password,
            active_field: LoginField::Totp,
            username: "alice".into(),
            password: "pw".into(),
            requires_2fa: true,
            temp_token: Some("tmp_abc".into()),
            ..Default::default()
        };
        assert_eq!(
            login.handle_key_down_with_clipboard(&mk_key(ctrl, "м", Some("м")), Some("123 456\n")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(login.totp_code, "123456");

        login.cycle_field();
        assert_eq!(login.active_field, LoginField::Username);
        assert_eq!(
            login.handle_key_down_with_clipboard(&mk_key(none, "backspace", None), None),
            LoginKeyOutcome::Changed
        );
        assert!(!login.requires_2fa);
        assert!(login.temp_token.is_none());
        assert!(login.totp_code.is_empty());
    }
}
