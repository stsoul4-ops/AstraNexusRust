use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::core::HSTRING;

use crate::escape_toast_xml;

pub const ASTRA_WINDOWS_APP_USER_MODEL_ID: &str = "ru.arlekin.AstraNexus.Rust";

/// Displays a native Windows 10/11 Toast notification for incoming messages.
pub fn show_message_toast(title: &str, body: &str) -> Result<(), String> {
    let xml_str = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        escape_toast_xml(title),
        escape_toast_xml(body)
    );
    show_raw_toast_xml(&xml_str)
}

/// Displays a high-priority Windows 10/11 incoming call Toast (`scenario="incomingCall"`).
pub fn show_incoming_call_toast(caller_name: &str, with_video: bool) -> Result<(), String> {
    let kind = if with_video {
        "Входящий видеозвонок"
    } else {
        "Входящий голосовой звонок"
    };
    let xml_str = format!(
        "<toast scenario=\"incomingCall\"><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><audio src=\"ms-winsoundevent:Notification.Looping.Call\" loop=\"true\"/></toast>",
        escape_toast_xml(caller_name),
        escape_toast_xml(kind)
    );
    show_raw_toast_xml(&xml_str)
}

fn show_raw_toast_xml(xml_str: &str) -> Result<(), String> {
    let doc = XmlDocument::new().map_err(|e| format!("XmlDocument::new failed: {e}"))?;
    doc.LoadXml(&HSTRING::from(xml_str))
        .map_err(|e| format!("XmlDocument::LoadXml failed: {e}"))?;
    let toast = ToastNotification::CreateToastNotification(&doc)
        .map_err(|e| format!("CreateToastNotification failed: {e}"))?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        ASTRA_WINDOWS_APP_USER_MODEL_ID,
    ))
    .map_err(|e| format!("CreateToastNotifierWithId failed: {e}"))?;
    notifier
        .Show(&toast)
        .map_err(|e| format!("ToastNotifier::Show failed: {e}"))
}
