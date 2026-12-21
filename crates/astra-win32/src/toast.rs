use std::sync::Once;

use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::core::HSTRING;
use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

use crate::{escape_toast_xml, registry};

pub const ASTRA_WINDOWS_APP_USER_MODEL_ID: &str = "ru.arlekin.AstraNexus.Rust";
pub const ASTRA_WINDOWS_APP_DISPLAY_NAME: &str = "Astra Nexus";
pub const ASTRA_WINDOWS_AUMID_REG_SUBKEY: &str =
    r"Software\Classes\AppUserModelId\ru.arlekin.AstraNexus.Rust";
pub const INCOMING_CALL_TOAST_TAG: &str = "incoming_call";
pub const INCOMING_CALL_TOAST_GROUP: &str = "calls";

static AUMID_PROCESS_INIT: Once = Once::new();

pub(crate) fn ensure_aumid_registered_under(
    subkey: &str,
    display_name: &str,
    icon_uri: Option<&str>,
) -> Result<(), String> {
    registry::ensure_hkcu_reg_sz(subkey, "DisplayName", display_name)?;
    if let Some(uri) = icon_uri.map(str::trim).filter(|s| !s.is_empty()) {
        registry::ensure_hkcu_reg_sz(subkey, "IconUri", uri)?;
    }
    Ok(())
}

/// Idempotently registers `ru.arlekin.AstraNexus.Rust` under `HKCU\Software\Classes\AppUserModelId`
/// (no administrator privileges required) and binds it to the current process for Windows 10/11
/// Toast notifications on Portable builds.
pub fn ensure_aumid_registered() -> Result<(), String> {
    ensure_aumid_registered_under(
        ASTRA_WINDOWS_AUMID_REG_SUBKEY,
        ASTRA_WINDOWS_APP_DISPLAY_NAME,
        None,
    )?;
    let aumid_w = registry::to_wide_null(ASTRA_WINDOWS_APP_USER_MODEL_ID);
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(aumid_w.as_ptr()) };
    if hr < 0 {
        tracing::debug!(
            hresult = hr,
            "SetCurrentProcessExplicitAppUserModelID returned non-S_OK (continuing with HKCU registration)"
        );
    }
    Ok(())
}

fn ensure_aumid_registered_once() {
    AUMID_PROCESS_INIT.call_once(|| {
        if let Err(err) = ensure_aumid_registered() {
            tracing::warn!(%err, "Windows HKCU AUMID registration failed");
        }
    });
}

/// Displays a native Windows 10/11 Toast notification for incoming messages.
pub fn show_message_toast(title: &str, body: &str) -> Result<(), String> {
    let xml_str = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        escape_toast_xml(title),
        escape_toast_xml(body)
    );
    show_raw_toast_xml(&xml_str, None)
}

pub(crate) fn build_incoming_call_toast_xml(caller_name: &str, with_video: bool) -> String {
    let kind = if with_video {
        "Входящий видеозвонок"
    } else {
        "Входящий голосовой звонок"
    };
    format!(
        "<toast scenario=\"incomingCall\"><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><audio silent=\"true\"/></toast>",
        escape_toast_xml(caller_name),
        escape_toast_xml(kind)
    )
}

/// Displays a high-priority Windows 10/11 incoming call Toast (`scenario="incomingCall"`).
/// Audio is marked silent because `CallTonePlayer` owns the in-app ringtone playback.
pub fn show_incoming_call_toast(caller_name: &str, with_video: bool) -> Result<(), String> {
    let xml_str = build_incoming_call_toast_xml(caller_name, with_video);
    show_raw_toast_xml(
        &xml_str,
        Some((INCOMING_CALL_TOAST_TAG, INCOMING_CALL_TOAST_GROUP)),
    )
}

/// Dismisses the active incoming-call Toast from Windows Action Center / notification history.
pub fn dismiss_incoming_call_toast() -> Result<(), String> {
    ensure_aumid_registered_once();
    let history = ToastNotificationManager::History()
        .map_err(|e| format!("ToastNotificationManager::History failed: {e}"))?;
    history
        .RemoveGroupedTagWithId(
            &HSTRING::from(INCOMING_CALL_TOAST_TAG),
            &HSTRING::from(INCOMING_CALL_TOAST_GROUP),
            &HSTRING::from(ASTRA_WINDOWS_APP_USER_MODEL_ID),
        )
        .map_err(|e| format!("ToastNotificationHistory::RemoveGroupedTagWithId failed: {e}"))
}

fn show_raw_toast_xml(xml_str: &str, tag_group: Option<(&str, &str)>) -> Result<(), String> {
    ensure_aumid_registered_once();
    let doc = XmlDocument::new().map_err(|e| format!("XmlDocument::new failed: {e}"))?;
    doc.LoadXml(&HSTRING::from(xml_str))
        .map_err(|e| format!("XmlDocument::LoadXml failed: {e}"))?;
    let toast = ToastNotification::CreateToastNotification(&doc)
        .map_err(|e| format!("CreateToastNotification failed: {e}"))?;
    if let Some((tag, group)) = tag_group {
        toast
            .SetTag(&HSTRING::from(tag))
            .map_err(|e| format!("ToastNotification::SetTag failed: {e}"))?;
        toast
            .SetGroup(&HSTRING::from(group))
            .map_err(|e| format!("ToastNotification::SetGroup failed: {e}"))?;
    }
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        ASTRA_WINDOWS_APP_USER_MODEL_ID,
    ))
    .map_err(|e| format!("CreateToastNotifierWithId failed: {e}"))?;
    notifier
        .Show(&toast)
        .map_err(|e| format!("ToastNotifier::Show failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

    #[test]
    fn incoming_call_toast_xml_is_silent_and_escapes_caller() {
        let xml = build_incoming_call_toast_xml("Alice <Admin> & \"Bob\"", false);
        assert!(xml.contains("scenario=\"incomingCall\""));
        assert!(xml.contains("<audio silent=\"true\"/>"));
        assert!(!xml.contains("Notification.Looping.Call"));
        assert!(!xml.contains("loop=\"true\""));
        assert!(xml.contains("Alice &lt;Admin&gt; &amp; &quot;Bob&quot;"));
        assert!(xml.contains("Входящий голосовой звонок"));

        let video_xml = build_incoming_call_toast_xml("Dana", true);
        assert!(video_xml.contains("<audio silent=\"true\"/>"));
        assert!(video_xml.contains("Входящий видеозвонок"));
    }

    #[test]
    fn dismiss_incoming_call_toast_does_not_panic_when_absent() {
        let _ = dismiss_incoming_call_toast();
    }

    #[test]
    fn hkcu_aumid_registration_is_idempotent_without_admin() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let test_subkey = format!(
            r"Software\Classes\AppUserModelId\ru.arlekin.AstraNexus.Rust.Test.{}_{}",
            std::process::id(),
            nanos
        );

        ensure_aumid_registered_under(&test_subkey, ASTRA_WINDOWS_APP_DISPLAY_NAME, None)
            .expect("first HKCU AUMID registration must succeed without elevation");
        assert_eq!(
            registry::read_reg_string(HKEY_CURRENT_USER, &test_subkey, "DisplayName").as_deref(),
            Some(ASTRA_WINDOWS_APP_DISPLAY_NAME)
        );

        // Second invocation is idempotent
        ensure_aumid_registered_under(&test_subkey, ASTRA_WINDOWS_APP_DISPLAY_NAME, None)
            .expect("repeated HKCU AUMID registration must be idempotent");
        assert_eq!(
            registry::read_reg_string(HKEY_CURRENT_USER, &test_subkey, "DisplayName").as_deref(),
            Some(ASTRA_WINDOWS_APP_DISPLAY_NAME)
        );

        registry::delete_hkcu_key(&test_subkey);
    }
}
