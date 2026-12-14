use std::sync::Arc;

use gpui::{ClipboardItem, Context, KeyDownEvent, div, prelude::*, px, rgb};
use parking_lot::Mutex;
use qrcode::{Color as QrColor, QrCode};

use astra_core::auth::QrCancelGuard;

use crate::ui::theme::AstraTheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTab {
    Password,
    QrCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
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
    pub username: String,
    pub password: String,
    pub totp_code: String,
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
            username: String::new(),
            password: String::new(),
            totp_code: String::new(),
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

    pub fn active_buffer_mut(&mut self) -> &mut String {
        match self.active_field {
            LoginField::Username => &mut self.username,
            LoginField::Password => &mut self.password,
            LoginField::Totp => &mut self.totp_code,
        }
    }

    pub fn cycle_field(&mut self) {
        self.active_field = match (self.active_field, self.requires_2fa) {
            (LoginField::Username, _) => LoginField::Password,
            (LoginField::Password, true) => LoginField::Totp,
            (LoginField::Password, false) => LoginField::Username,
            (LoginField::Totp, _) => LoginField::Username,
        };
    }

    pub fn handle_key_down<V: 'static>(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<V>,
    ) -> LoginKeyOutcome {
        if self.tab != LoginTab::Password || self.submitting {
            return LoginKeyOutcome::Ignored;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if (mods.platform || mods.control) && key.eq_ignore_ascii_case("v") {
            if let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let clean = clip.replace(['\r', '\n'], "");
                if !clean.is_empty() {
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
            "enter" => {
                if self.active_field == LoginField::Username && self.password.is_empty() {
                    self.active_field = LoginField::Password;
                    return LoginKeyOutcome::Changed;
                }
                LoginKeyOutcome::SubmitPassword
            }
            "backspace" => {
                if self.active_buffer_mut().pop().is_some() {
                    LoginKeyOutcome::Changed
                } else {
                    LoginKeyOutcome::Ignored
                }
            }
            "escape" => {
                if !self.active_buffer_mut().is_empty() {
                    self.active_buffer_mut().clear();
                    LoginKeyOutcome::Changed
                } else {
                    LoginKeyOutcome::Ignored
                }
            }
            "space" => {
                if self.active_field == LoginField::Password {
                    self.password.push(' ');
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
                    self.active_buffer_mut().push_str(ch);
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

    #[test]
    fn generates_qr_matrix_for_astra_qr_payload() {
        let m =
            QrMatrixRender::from_payload("astra-qr:qr_test_123:secret_abc_999").expect("qr matrix");
        assert!(m.size >= 21);
        assert_eq!(m.dark_modules.len(), m.size * m.size);
        assert!(m.dark_modules.iter().any(|&b| b));
    }
}
