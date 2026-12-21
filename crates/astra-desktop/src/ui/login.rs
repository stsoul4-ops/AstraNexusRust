use std::sync::Arc;

use gpui::{ClipboardItem, Context, KeyDownEvent, div, prelude::*, px, rgb};
use parking_lot::Mutex;
use qrcode::{Color as QrColor, QrCode};

use astra_core::auth::QrCancelGuard;
use astra_core::models::{
    TgAuthConfigResponse, TgProxyInfo, TgVerifyStartResponse, TgVerifyStatusResponse,
};

use crate::ui::prefs::is_ctrl_shortcut;
use crate::ui::theme::AstraTheme;

pub const REGISTER_AVATAR_CHOICES: [&str; 12] = [
    "🦊", "👾", "⚡", "🚀", "🐱", "🐺", "🛡️", "💎", "🔮", "👑", "🔥", "🎧",
];

pub const RESET_PASSWORD_E2EE_WARNING: &str = "Восстановление пароля вернёт доступ к аккаунту, но не расшифрует старые E2EE-сообщения без файла резервной копии ключей.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTab {
    Password,
    Register,
    QrCode,
    ResetPassword,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
    DisplayName,
    Username,
    Password,
    ConfirmPassword,
    Totp,
    ResetCode,
    NewPassword,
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

#[derive(Debug)]
pub struct QrInitCancelGuard {
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl QrInitCancelGuard {
    pub fn new(cancel_tx: tokio::sync::oneshot::Sender<()>) -> Self {
        Self {
            cancel_tx: Some(cancel_tx),
        }
    }

    pub fn cancel(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for QrInitCancelGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UsernameCheckState {
    #[default]
    Idle,
    Checking(String),
    Available(String),
    Unavailable {
        username: String,
        reason: String,
    },
}

pub struct LoginScreenState {
    pub tab: LoginTab,
    pub active_field: LoginField,
    pub display_name: String,
    pub register_avatar: String,
    pub username: String,
    pub password: String,
    pub confirm_password: String,
    pub totp_code: String,
    pub reset_code: String,
    pub new_password: String,
    pub temp_token: Option<String>,
    pub requires_2fa: bool,
    pub submitting: bool,
    pub error_message: Option<String>,
    pub info_message: Option<String>,
    pub username_check_gen: u64,
    pub username_check_state: UsernameCheckState,
    pub qr_loading: bool,
    pub qr_payload: Option<String>,
    pub qr_matrix: Option<QrMatrixRender>,
    pub qr_status_text: String,
    pub qr_expires_at_ms: Option<i64>,
    pub qr_expired: bool,
    pub qr_cancel_guard: Option<Arc<Mutex<Option<QrCancelGuard>>>>,
    pub qr_session_gen: u64,
    pub qr_init_cancel_guard: Option<QrInitCancelGuard>,
    pub tg_config: Option<TgAuthConfigResponse>,
    pub tg_config_loading: bool,
    pub tg_verify_session: Option<TgVerifyStartResponse>,
    pub tg_verify_status: Option<TgVerifyStatusResponse>,
    pub tg_verify_busy: bool,
    pub tg_verify_gen: u64,
    pub tg_verify_cancel_guard: Option<QrInitCancelGuard>,
    pub tg_proxy: Option<TgProxyInfo>,
    pub tg_proxy_busy: bool,
    pub tg_reset_busy: bool,
    pub tg_notice: Option<(bool, String)>,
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
            confirm_password: String::new(),
            totp_code: String::new(),
            reset_code: String::new(),
            new_password: String::new(),
            temp_token: None,
            requires_2fa: false,
            submitting: false,
            error_message: None,
            info_message: None,
            username_check_gen: 0,
            username_check_state: UsernameCheckState::Idle,
            qr_loading: false,
            qr_payload: None,
            qr_matrix: None,
            qr_status_text: "Нажмите «Обновить QR», чтобы сгенерировать код входа".to_string(),
            qr_expires_at_ms: None,
            qr_expired: false,
            qr_cancel_guard: None,
            qr_session_gen: 0,
            qr_init_cancel_guard: None,
            tg_config: None,
            tg_config_loading: false,
            tg_verify_session: None,
            tg_verify_status: None,
            tg_verify_busy: false,
            tg_verify_gen: 0,
            tg_verify_cancel_guard: None,
            tg_proxy: None,
            tg_proxy_busy: false,
            tg_reset_busy: false,
            tg_notice: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKeyOutcome {
    Ignored,
    Changed,
    SubmitPassword,
    SubmitRegister,
    SubmitResetPassword,
}

impl LoginScreenState {
    pub fn cancel_qr(&mut self) {
        self.qr_session_gen = self.qr_session_gen.wrapping_add(1);
        if let Some(mut guard) = self.qr_init_cancel_guard.take() {
            guard.cancel();
        }
        if let Some(guard_arc) = self.qr_cancel_guard.take()
            && let Some(mut g) = guard_arc.lock().take()
        {
            g.cancel();
        }
        self.qr_loading = false;
        self.qr_expires_at_ms = None;
        self.qr_expired = false;
    }

    pub fn begin_qr_init(&mut self) -> (u64, tokio::sync::oneshot::Receiver<()>) {
        self.cancel_qr();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.qr_init_cancel_guard = Some(QrInitCancelGuard::new(tx));
        self.qr_loading = true;
        self.qr_payload = None;
        self.qr_matrix = None;
        self.qr_expires_at_ms = None;
        self.qr_expired = false;
        self.qr_status_text = "Генерация QR-кода и подписка на комнату qr:<id>...".into();
        self.error_message = None;
        (self.qr_session_gen, rx)
    }

    pub fn is_active_qr_generation(&self, session_gen: u64) -> bool {
        self.tab == LoginTab::QrCode && self.qr_session_gen == session_gen
    }

    pub fn cancel_tg_verify(&mut self) {
        self.tg_verify_gen = self.tg_verify_gen.wrapping_add(1);
        if let Some(mut guard) = self.tg_verify_cancel_guard.take() {
            guard.cancel();
        }
        self.tg_verify_busy = false;
        self.tg_verify_session = None;
        self.tg_verify_status = None;
        self.tg_notice = None;
    }

    pub fn begin_tg_verify_session(&mut self) -> (u64, tokio::sync::oneshot::Receiver<()>) {
        self.cancel_tg_verify();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tg_verify_cancel_guard = Some(QrInitCancelGuard::new(tx));
        self.tg_verify_busy = true;
        self.tg_notice = None;
        (self.tg_verify_gen, rx)
    }

    pub fn is_tg_verified(&self) -> bool {
        self.tg_verify_status.as_ref().is_some_and(|s| s.verified)
            && self
                .tg_verify_session
                .as_ref()
                .is_some_and(|s| !s.token.trim().is_empty())
    }

    pub fn verified_tg_token(&self) -> Option<String> {
        if self.is_tg_verified() {
            self.tg_verify_session.as_ref().map(|s| s.token.clone())
        } else {
            None
        }
    }

    pub fn reset_username_check(&mut self) {
        self.username_check_gen = self.username_check_gen.wrapping_add(1);
        self.username_check_state = UsernameCheckState::Idle;
    }

    pub fn format_qr_countdown(expires_at_ms: i64, now_ms: i64) -> Option<String> {
        if expires_at_ms <= now_ms {
            return None;
        }
        let rem_secs = ((expires_at_ms - now_ms + 999) / 1000).max(1);
        Some(format!("{}:{:02}", rem_secs / 60, rem_secs % 60))
    }

    pub fn reset_2fa(&mut self) {
        self.requires_2fa = false;
        self.temp_token = None;
        self.totp_code.clear();
    }

    pub fn switch_to_reset_password(&mut self) {
        self.cancel_qr();
        self.cancel_tg_verify();
        self.reset_username_check();
        self.reset_2fa();
        self.confirm_password.clear();
        self.tab = LoginTab::ResetPassword;
        self.error_message = None;
        self.info_message = None;
        self.active_field = if self.username.trim().is_empty() {
            LoginField::Username
        } else {
            LoginField::ResetCode
        };
    }

    pub fn switch_to_password_login(&mut self) {
        self.cancel_qr();
        self.cancel_tg_verify();
        self.reset_username_check();
        self.confirm_password.clear();
        self.tab = LoginTab::Password;
        self.error_message = None;
        self.info_message = None;
        if matches!(
            self.active_field,
            LoginField::DisplayName
                | LoginField::ResetCode
                | LoginField::NewPassword
                | LoginField::ConfirmPassword
        ) {
            self.active_field = if self.username.trim().is_empty() {
                LoginField::Username
            } else {
                LoginField::Password
            };
        }
    }

    pub fn active_buffer_mut(&mut self) -> &mut String {
        match self.active_field {
            LoginField::DisplayName => &mut self.display_name,
            LoginField::Username => &mut self.username,
            LoginField::Password => &mut self.password,
            LoginField::ConfirmPassword => &mut self.confirm_password,
            LoginField::Totp => &mut self.totp_code,
            LoginField::ResetCode => &mut self.reset_code,
            LoginField::NewPassword => &mut self.new_password,
        }
    }

    pub fn cycle_field(&mut self) {
        self.active_field = match (self.tab, self.active_field, self.requires_2fa) {
            (LoginTab::Register, LoginField::DisplayName, _) => LoginField::Username,
            (LoginTab::Register, LoginField::Username, _) => LoginField::Password,
            (LoginTab::Register, LoginField::Password, _) => LoginField::ConfirmPassword,
            (LoginTab::Register, _, _) => LoginField::DisplayName,
            (LoginTab::ResetPassword, LoginField::Username, _) => LoginField::ResetCode,
            (LoginTab::ResetPassword, LoginField::ResetCode, _) => LoginField::NewPassword,
            (LoginTab::ResetPassword, LoginField::NewPassword, _) => LoginField::ConfirmPassword,
            (LoginTab::ResetPassword, _, _) => LoginField::Username,
            (_, LoginField::DisplayName, _) => LoginField::Username,
            (_, LoginField::Username, _) => LoginField::Password,
            (_, LoginField::Password, true) => LoginField::Totp,
            (_, LoginField::Password, false) => LoginField::Username,
            (
                _,
                LoginField::ConfirmPassword
                | LoginField::Totp
                | LoginField::ResetCode
                | LoginField::NewPassword,
                _,
            ) => LoginField::Username,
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
        if !matches!(
            self.tab,
            LoginTab::Password | LoginTab::Register | LoginTab::ResetPassword
        ) || self.submitting
        {
            return LoginKeyOutcome::Ignored;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if is_ctrl_shortcut(event, "v", 'м') {
            if let Some(clip) = clipboard_text {
                let mut clean = clip.replace(['\r', '\n'], "");
                if self.active_field == LoginField::Totp {
                    clean.retain(|c| !c.is_whitespace());
                } else if self.active_field == LoginField::ResetCode {
                    clean = astra_core::models::normalize_reset_code(&clean);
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
                        if self.requires_2fa && self.temp_token.is_some() {
                            self.active_field = LoginField::Totp;
                        } else {
                            self.active_field = LoginField::Password;
                        }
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
                    if self.active_field == LoginField::Password && self.confirm_password.is_empty()
                    {
                        self.active_field = LoginField::ConfirmPassword;
                        return LoginKeyOutcome::Changed;
                    }
                    LoginKeyOutcome::SubmitRegister
                }
                LoginTab::ResetPassword => {
                    if self.active_field == LoginField::Username
                        && self.reset_code.trim().is_empty()
                    {
                        self.active_field = LoginField::ResetCode;
                        return LoginKeyOutcome::Changed;
                    }
                    if self.active_field == LoginField::ResetCode && self.new_password.is_empty() {
                        self.active_field = LoginField::NewPassword;
                        return LoginKeyOutcome::Changed;
                    }
                    if self.active_field == LoginField::NewPassword
                        && self.confirm_password.is_empty()
                    {
                        self.active_field = LoginField::ConfirmPassword;
                        return LoginKeyOutcome::Changed;
                    }
                    LoginKeyOutcome::SubmitResetPassword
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
                    LoginField::Password
                        | LoginField::ConfirmPassword
                        | LoginField::DisplayName
                        | LoginField::NewPassword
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
                    } else if self.active_field == LoginField::ResetCode {
                        ch.chars()
                            .filter(|c| !c.is_control() && !c.is_whitespace())
                            .collect::<String>()
                            .to_ascii_uppercase()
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
    masked_password_display_with_placeholder(password, active, "Введите пароль")
}

pub fn masked_password_display_with_placeholder(
    password: &str,
    active: bool,
    placeholder: &str,
) -> String {
    if password.is_empty() {
        return if active {
            "▌".to_string()
        } else {
            placeholder.to_string()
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

        // Enter advances DisplayName -> Username -> Password -> ConfirmPassword -> SubmitRegister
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
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.active_field, LoginField::ConfirmPassword);
        assert_eq!(
            st.handle_key_down_with_clipboard(&mk_key(ctrl, "v", None), Some("pass1234")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(st.confirm_password, "pass1234");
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

    #[test]
    fn canceling_qr_during_init_fires_cancel_channel_bumps_generation_and_rejects_stale_events() {
        let mut login = LoginScreenState {
            tab: LoginTab::QrCode,
            ..Default::default()
        };
        let (gen1, mut rx1) = login.begin_qr_init();
        assert!(login.qr_loading);
        assert!(login.is_active_qr_generation(gen1));

        // Switching to Password tab mid-init cancels in-flight QR init and bumps generation
        login.cancel_qr();
        login.tab = LoginTab::Password;
        assert!(!login.qr_loading);
        assert!(rx1.try_recv().is_ok());
        assert!(!login.is_active_qr_generation(gen1));

        // Starting QR again yields a strictly newer generation while old generation remains rejected
        login.tab = LoginTab::QrCode;
        let (gen2, mut rx2) = login.begin_qr_init();
        assert_ne!(gen1, gen2);
        assert!(!login.is_active_qr_generation(gen1));
        assert!(login.is_active_qr_generation(gen2));

        // Dropping LoginScreenState guarantees pending init/polling cancellation
        drop(login);
        assert!(rx2.try_recv().is_ok());
    }

    #[test]
    fn login_reset_password_tab_normalization_cycling_and_e2ee_warning() {
        assert!(RESET_PASSWORD_E2EE_WARNING.contains("E2EE"));
        assert!(RESET_PASSWORD_E2EE_WARNING.contains("резервной копии"));

        let mut login = LoginScreenState::default();
        login.switch_to_reset_password();
        assert_eq!(login.tab, LoginTab::ResetPassword);
        assert_eq!(login.active_field, LoginField::Username);

        // If username is already present, focus jumps straight to ResetCode.
        login.username = "alice".into();
        login.switch_to_reset_password();
        assert_eq!(login.active_field, LoginField::ResetCode);

        // Cyrillic Ctrl+M paste normalizes reset code (strips spaces/newlines and uppercases).
        let paste_cyr = mk_key(gpui::Modifiers::control(), "м", None);
        assert_eq!(
            login.handle_key_down_with_clipboard(&paste_cyr, Some("  ab 12 cd-34 \n")),
            LoginKeyOutcome::Changed
        );
        assert_eq!(login.reset_code, "AB12CD-34");

        // Tab cycles ResetCode -> NewPassword -> ConfirmPassword -> Username.
        let tab_key = mk_key(gpui::Modifiers::default(), "tab", None);
        assert_eq!(
            login.handle_key_down_with_clipboard(&tab_key, None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(login.active_field, LoginField::NewPassword);

        // Type password, press Enter -> ConfirmPassword, fill ConfirmPassword, press Enter -> submit.
        let char_key = mk_key(gpui::Modifiers::default(), "s", Some("secret12"));
        assert_eq!(
            login.handle_key_down_with_clipboard(&char_key, None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(
            masked_password_display_with_placeholder(&login.new_password, false, "Новый пароль"),
            "••••••••"
        );

        let enter_key = mk_key(gpui::Modifiers::default(), "enter", None);
        assert_eq!(
            login.handle_key_down_with_clipboard(&enter_key, None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(login.active_field, LoginField::ConfirmPassword);
        assert_eq!(
            login.handle_key_down_with_clipboard(&char_key, None),
            LoginKeyOutcome::Changed
        );
        assert_eq!(login.confirm_password, "secret12");
        assert_eq!(
            login.handle_key_down_with_clipboard(&enter_key, None),
            LoginKeyOutcome::SubmitResetPassword
        );

        // Switching back to password login restores Password tab, clears confirm_password, and sets valid active field.
        login.switch_to_password_login();
        assert_eq!(login.tab, LoginTab::Password);
        assert_eq!(login.active_field, LoginField::Password);
        assert!(login.confirm_password.is_empty());
    }

    #[test]
    fn qr_countdown_and_username_check_reset_work() {
        assert_eq!(
            LoginScreenState::format_qr_countdown(160_000, 10_000).as_deref(),
            Some("2:30")
        );
        assert_eq!(
            LoginScreenState::format_qr_countdown(10_500, 10_000).as_deref(),
            Some("0:01")
        );
        assert_eq!(LoginScreenState::format_qr_countdown(10_000, 10_000), None);
        assert_eq!(LoginScreenState::format_qr_countdown(9_000, 10_000), None);

        let mut login = LoginScreenState {
            tab: LoginTab::QrCode,
            qr_expires_at_ms: Some(150_000),
            qr_expired: false,
            username_check_state: super::UsernameCheckState::Available("alice".into()),
            ..Default::default()
        };
        login.cancel_qr();
        assert!(login.qr_expires_at_ms.is_none());
        assert!(!login.qr_expired);

        login.qr_expired = true;
        login.qr_expires_at_ms = Some(123_456);
        let _ = login.begin_qr_init();
        assert!(login.qr_expires_at_ms.is_none());
        assert!(!login.qr_expired);

        let prev_gen = login.username_check_gen;
        login.reset_username_check();
        assert_ne!(login.username_check_gen, prev_gen);
        assert_eq!(login.username_check_state, super::UsernameCheckState::Idle);

        let (vgen, _rx) = login.begin_tg_verify_session();
        assert!(login.tg_verify_busy);
        login.tg_verify_session = Some(astra_core::models::TgVerifyStartResponse {
            ok: true,
            token: "tok_reg_1".into(),
            bot_username: "astra_bot".into(),
            deep_link: "https://t.me/astra_bot?start=reg_tok_reg_1".into(),
            expires_at: 200_000,
            ttl_sec: 600,
            status: "pending".into(),
            proxy: None,
        });
        login.tg_verify_status = Some(astra_core::models::TgVerifyStatusResponse {
            ok: true,
            status: "verified".into(),
            verified: true,
            expires_at: 200_000,
            error_message: None,
        });
        assert!(login.is_tg_verified());
        assert_eq!(login.verified_tg_token().as_deref(), Some("tok_reg_1"));
        login.cancel_tg_verify();
        assert_ne!(login.tg_verify_gen, vgen);
        assert!(!login.is_tg_verified());
    }
}
