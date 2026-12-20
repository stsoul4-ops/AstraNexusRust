use std::sync::Arc;

use astra_core::models::{NexusAttachment, NexusMessage, canonicalize_channel_id};
use gpui::{
    App, Context, Corners, FontWeight, ImageSource, MouseButton, ObjectFit, RenderImage,
    SharedString, div, img, prelude::*, px, rgba,
};

use crate::rtc::voice_notes::{MediaAudioPcm, format_mm_ss};
use crate::ui::media_notes::{MediaNotesRenderSnapshot, pick_video_frame_for_time};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AstraWorkspaceView, detect_image_format_from_bytes, format_bytes};

pub const VIEW_ONCE_PLAYBACK_KEY_PREFIX: &str = "view-once:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewOnceCardKind {
    Consumed,
    Sending,
    SentPending,
    ReadyToOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewOnceMediaKind {
    Image,
    Audio,
    Video,
    File,
    TextOnly,
}

#[derive(Clone)]
pub enum ViewOnceRevealedMedia {
    None,
    Image(Arc<RenderImage>),
    Audio {
        audio: Arc<MediaAudioPcm>,
        playback_key: String,
    },
    Video {
        duration_sec: f32,
        frames: Vec<(u32, Arc<RenderImage>)>,
        audio: Option<Arc<MediaAudioPcm>>,
        playback_key: String,
    },
    GenericFile {
        size_bytes: usize,
        decode_note: Option<String>,
    },
}

impl ViewOnceRevealedMedia {
    pub fn drop_gpu_images(self, cx: &mut App) {
        match self {
            Self::Image(img) => {
                cx.drop_image(img, None);
            }
            Self::Video { frames, .. } => {
                for (_, frame) in frames {
                    cx.drop_image(frame, None);
                }
            }
            Self::None | Self::Audio { .. } | Self::GenericFile { .. } => {}
        }
    }
}

#[derive(Clone)]
pub struct ViewOnceRevealedContent {
    pub text: String,
    pub file_name: String,
    pub mime_type: String,
    pub author_preview: bool,
    pub media: ViewOnceRevealedMedia,
}

impl ViewOnceRevealedContent {
    pub fn drop_gpu_images(self, cx: &mut App) {
        self.media.drop_gpu_images(cx);
    }
}

#[derive(Clone)]
pub enum ViewOnceViewerStatus {
    Loading,
    Ready(ViewOnceRevealedContent),
    Error { message: String, can_retry: bool },
}

#[derive(Clone)]
pub struct ViewOnceViewerState {
    pub channel_id: String,
    pub message_id: String,
    pub author_name: String,
    pub generation: u64,
    pub status: ViewOnceViewerStatus,
}

impl ViewOnceViewerState {
    pub fn drop_gpu_images(self, cx: &mut App) {
        if let ViewOnceViewerStatus::Ready(content) = self.status {
            content.drop_gpu_images(cx);
        }
    }
}

/// Classifies the timeline card state for a View-Once message (matches Electron `MessageBubble.tsx`).
pub fn classify_view_once_card(msg: &NexusMessage, me_user_id: &str) -> ViewOnceCardKind {
    if msg.view_once_consumed.unwrap_or(false) {
        return ViewOnceCardKind::Consumed;
    }
    if msg.delivery_state.is_some() || msg.id.starts_with("tmp_") {
        return ViewOnceCardKind::Sending;
    }
    let canon = canonicalize_channel_id(&msg.channel_id);
    if !me_user_id.is_empty() && msg.user_id == me_user_id && !canon.starts_with("saved:") {
        return ViewOnceCardKind::SentPending;
    }
    ViewOnceCardKind::ReadyToOpen
}

/// Ensures disk cache never reads or persists View-Once or E2EE attachments.
pub fn should_use_disk_cache_for_attachment(att: &NexusAttachment, is_e2ee: bool) -> bool {
    !is_e2ee && !att.view_once.unwrap_or(false)
}

/// Classifies downloaded/decrypted View-Once media bytes into a viewer renderer mode.
pub fn classify_view_once_media_kind(
    mime: &str,
    file_name: &str,
    bytes: Option<&[u8]>,
) -> ViewOnceMediaKind {
    let Some(raw) = bytes else {
        return ViewOnceMediaKind::TextOnly;
    };
    if detect_image_format_from_bytes(raw).is_some() {
        return ViewOnceMediaKind::Image;
    }

    let mime_lower = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let name_lower = file_name
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if mime_lower.starts_with("image/")
        || [
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".avif", ".svg",
        ]
        .iter()
        .any(|ext| name_lower.ends_with(ext))
    {
        return ViewOnceMediaKind::Image;
    }

    if mime_lower.starts_with("audio/")
        || name_lower.contains("voice_")
        || [".wav", ".ogg", ".mp3", ".m4a", ".aac", ".opus"]
            .iter()
            .any(|ext| name_lower.ends_with(ext))
    {
        return ViewOnceMediaKind::Audio;
    }

    if mime_lower.starts_with("video/")
        || name_lower.contains("videonote_")
        || [".mp4", ".mov", ".m4v", ".webm", ".mkv"]
            .iter()
            .any(|ext| name_lower.ends_with(ext))
    {
        return ViewOnceMediaKind::Video;
    }

    if raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WAVE" {
        return ViewOnceMediaKind::Audio;
    }

    ViewOnceMediaKind::File
}

#[allow(clippy::too_many_arguments)]
pub fn render_view_once_timeline_card(
    msg_idx: usize,
    channel_id: String,
    message_id: String,
    author_name: String,
    card_kind: ViewOnceCardKind,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let card_id = SharedString::from(format!("vo-card-{msg_idx}-{message_id}"));

    let (title, subtitle, bg_col, border_col, icon_bg, icon_fg, title_fg, sub_fg) = match card_kind
    {
        ViewOnceCardKind::Consumed => (
            "Просмотрено",
            "Одноразовое сообщение открыто и удалено",
            rgba(0xffffff0a),
            rgba(0xffffff1a),
            rgba(0xffffff0e),
            AstraTheme::text_muted(),
            AstraTheme::text_secondary(),
            AstraTheme::text_muted(),
        ),
        ViewOnceCardKind::Sending => (
            "Отправка одноразового сообщения...",
            "Ожидает доставки на сервер",
            rgba(0xf9731618),
            rgba(0xf9731644),
            rgba(0xf9731628),
            AstraTheme::accent_view_once(),
            AstraTheme::text_primary(),
            rgba(0xfdba74cc),
        ),
        ViewOnceCardKind::SentPending => (
            "Отправлено на 1 просмотр",
            "Собеседник ещё не открыл сообщение",
            rgba(0xf973161c),
            rgba(0xf9731652),
            rgba(0xf9731630),
            AstraTheme::accent_view_once(),
            AstraTheme::text_primary(),
            rgba(0xfdba74d8),
        ),
        ViewOnceCardKind::ReadyToOpen => (
            "Одноразовое сообщение — нажмите, чтобы открыть",
            "Исчезнет сразу после закрытия",
            rgba(0x2b140ee8),
            rgba(0xf9731680),
            rgba(0xf9731638),
            AstraTheme::accent_view_once(),
            AstraTheme::text_primary(),
            rgba(0xfdba74ff),
        ),
    };

    let mut card = div()
        .id(card_id)
        .h(px(58.0))
        .w(px(344.0))
        .max_w_full()
        .px_3()
        .rounded(px(16.0))
        .overflow_hidden()
        .bg(bg_col)
        .border_1()
        .border_color(border_col)
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .size(px(36.0))
                .flex_shrink_0()
                .rounded(px(11.0))
                .bg(icon_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(icon_fg)
                .child("🔥"),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(title_fg)
                        .child(title),
                )
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(10.5))
                        .text_color(sub_fg)
                        .child(subtitle),
                ),
        );

    if card_kind == ViewOnceCardKind::ReadyToOpen {
        card = card
            .cursor_pointer()
            .hover(|s| s.border_color(rgba(0xfb923ce0)).bg(rgba(0x361910f2)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_view_once_message(
                    channel_id.clone(),
                    message_id.clone(),
                    author_name.clone(),
                    cx,
                );
            }));
    }

    card.into_any_element()
}

pub fn render_view_once_viewer_modal(
    viewer: &ViewOnceViewerState,
    media_notes: &MediaNotesRenderSnapshot,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let is_ready = matches!(viewer.status, ViewOnceViewerStatus::Ready(_));
    let is_author_preview = matches!(
        viewer.status,
        ViewOnceViewerStatus::Ready(ref c) if c.author_preview
    );

    let header_pill_text = if is_author_preview {
        "🔥 Одноразовое сообщение • Предпросмотр автора"
    } else {
        "🔥 Одноразовое сообщение • Исчезнет сразу после закрытия"
    };

    let body: gpui::AnyElement = match &viewer.status {
        ViewOnceViewerStatus::Loading => div()
            .min_w(px(340.0))
            .px_6()
            .py_10()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(div().text_size(px(28.0)).child("🔥"))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_primary())
                    .child("Открытие защищённого сообщения..."),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_secondary())
                    .child("Расшифровка и загрузка только в оперативную память"),
            )
            .into_any_element(),

        ViewOnceViewerStatus::Error { message, can_retry } => {
            let mut col = div()
                .max_w(px(420.0))
                .px_6()
                .py_8()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .child(div().text_size(px(24.0)).child("🛡️"))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::danger_text())
                        .child("Не удалось открыть сообщение"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_light())
                        .child(message.clone()),
                );
            if *can_retry {
                col = col.child(
                    div()
                        .id("btn-view-once-retry")
                        .mt_1()
                        .px_4()
                        .py(px(7.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.retry_view_once_viewer(cx);
                        }))
                        .child("↻ Повторить"),
                );
            }
            col.into_any_element()
        }

        ViewOnceViewerStatus::Ready(content) => {
            render_ready_view_once_content(viewer, content, media_notes, cx)
        }
    };

    let close_label = if is_ready {
        "✕ Закрыть и уничтожить"
    } else {
        "✕ Закрыть"
    };

    div()
        .id("view-once-viewer-modal-root")
        .occlude()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_4()
        .p_6()
        .child(
            div()
                .id("view-once-viewer-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x05030be6))
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_view_once_viewer(cx);
                })),
        )
        .child(
            div()
                .id("view-once-viewer-pill")
                .relative()
                .px_4()
                .py(px(6.0))
                .rounded_full()
                .bg(rgba(0xf973162b))
                .border_1()
                .border_color(rgba(0xf9731666))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgba(0xfed7aaff))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(header_pill_text),
        )
        .child(
            div()
                .id("view-once-viewer-card")
                .relative()
                .max_w(px(760.0))
                .max_h(px(620.0))
                .rounded(px(24.0))
                .overflow_hidden()
                .shadow(AstraTheme::island_shadows())
                .border_1()
                .border_color(rgba(0xf9731666))
                .p_5()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(24.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .when(!viewer.author_name.trim().is_empty(), |card| {
                    card.child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .text_color(AstraTheme::text_secondary())
                            .child(format!("Отправитель: {}", viewer.author_name)),
                    )
                })
                .child(body),
        )
        .child(
            div()
                .id("btn-view-once-destroy-close")
                .relative()
                .px_5()
                .py(px(9.0))
                .rounded_full()
                .cursor_pointer()
                .bg(rgba(0xffffff1a))
                .hover(|s| s.bg(rgba(0xffffff2c)))
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_view_once_viewer(cx);
                }))
                .child(close_label),
        )
        .into_any_element()
}

fn render_ready_view_once_content(
    viewer: &ViewOnceViewerState,
    content: &ViewOnceRevealedContent,
    media_notes: &MediaNotesRenderSnapshot,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let mut col = div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_3();

    match &content.media {
        ViewOnceRevealedMedia::None => {}
        ViewOnceRevealedMedia::Image(render_img) => {
            let img_id = SharedString::from(format!(
                "vo-img-{}-{}-{}",
                viewer.generation, viewer.message_id, render_img.id.0
            ));
            col = col.child(
                div()
                    .max_w(px(680.0))
                    .max_h(px(440.0))
                    .rounded(px(16.0))
                    .overflow_hidden()
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(ImageSource::Render(render_img.clone()))
                            .id(img_id)
                            .max_w(px(680.0))
                            .max_h(px(440.0))
                            .object_fit(ObjectFit::Contain),
                    ),
            );
        }
        ViewOnceRevealedMedia::Audio {
            audio,
            playback_key,
        } => {
            let active_pb = media_notes
                .playback
                .as_ref()
                .filter(|p| p.key == *playback_key);
            let is_playing = active_pb.is_some_and(|p| p.is_playing);
            let current_sec = active_pb.map(|p| p.current_sec).unwrap_or(0.0);
            let total_sec = audio.duration_sec.max(0.1);
            let frac = (current_sec / total_sec).clamp(0.0, 1.0);
            col = col.child(render_ephemeral_media_transport(
                "btn-view-once-audio-toggle",
                "🎤 Одноразовое аудиосообщение",
                &content.file_name,
                is_playing,
                current_sec,
                total_sec,
                frac,
                cx,
            ));
        }
        ViewOnceRevealedMedia::Video {
            duration_sec,
            frames,
            playback_key,
            ..
        } => {
            let active_pb = media_notes
                .playback
                .as_ref()
                .filter(|p| p.key == *playback_key);
            let silent_sv = media_notes
                .silent_video
                .as_ref()
                .filter(|s| s.0 == *playback_key);
            let (is_playing, current_sec) = if let Some(pb) = active_pb {
                (pb.is_playing, pb.current_sec)
            } else if let Some(sv) = silent_sv {
                (sv.3, sv.1)
            } else {
                (false, 0.0)
            };
            let total_sec = (*duration_sec).max(0.1);
            let frac = (current_sec / total_sec).clamp(0.0, 1.0);
            if let Some(frame) = pick_video_frame_for_time(frames, current_sec) {
                let frame_id = SharedString::from(format!(
                    "vo-vid-{}-{}-{}",
                    viewer.generation, viewer.message_id, frame.id.0
                ));
                col = col.child(
                    div()
                        .size(px(280.0))
                        .rounded(px(20.0))
                        .overflow_hidden()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(rgba(0xf9731666))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(ImageSource::Render(frame))
                                .id(frame_id)
                                .size(px(280.0))
                                .object_fit(ObjectFit::Contain),
                        ),
                );
            }
            col = col.child(render_ephemeral_media_transport(
                "btn-view-once-video-toggle",
                "🎬 Одноразовое видео",
                &content.file_name,
                is_playing,
                current_sec,
                total_sec,
                frac,
                cx,
            ));
        }
        ViewOnceRevealedMedia::GenericFile {
            size_bytes,
            decode_note,
        } => {
            col = col.child(
                div()
                    .w(px(360.0))
                    .max_w_full()
                    .p_4()
                    .rounded(px(16.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .child(format!("📄 {}", content.file_name)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .child(format!(
                                "{} • {}",
                                content.mime_type,
                                format_bytes(*size_bytes as u64)
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::text_muted())
                            .child(decode_note.clone().unwrap_or_else(|| {
                                "Предпросмотр этого формата недоступен. Сохранение на диск отключено для одноразовых сообщений.".to_string()
                            })),
                    ),
            );
        }
    }

    if !content.text.trim().is_empty() {
        let is_text_only = matches!(content.media, ViewOnceRevealedMedia::None);
        col = col.child(
            div()
                .max_w(px(620.0))
                .when(is_text_only, |d| d.min_w(px(280.0)))
                .px_4()
                .py_3()
                .rounded(px(14.0))
                .bg(rgba(0xffffff0f))
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .text_size(if is_text_only { px(15.0) } else { px(13.5) })
                .text_color(AstraTheme::text_primary())
                .child(content.text.clone()),
        );
    }

    col.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_ephemeral_media_transport(
    btn_id: &'static str,
    kind_label: &'static str,
    file_name: &str,
    is_playing: bool,
    current_sec: f32,
    total_sec: f32,
    progress_frac: f32,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let pct = (progress_frac.clamp(0.0, 1.0) * 100.0).round() as u32;
    let time_lbl = format!(
        "{} / {}",
        format_mm_ss(current_sec),
        format_mm_ss(total_sec)
    );

    div()
        .w(px(340.0))
        .max_w_full()
        .p_3()
        .rounded(px(16.0))
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(rgba(0xf973164d))
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .id(btn_id)
                .size(px(38.0))
                .flex_shrink_0()
                .rounded_full()
                .cursor_pointer()
                .bg(AstraTheme::accent_view_once())
                .hover(|s| s.opacity(0.9))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::bg_void())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_view_once_media_playback(cx);
                }))
                .child(if is_playing { "❚❚" } else { "▶" }),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(kind_label),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(5.0))
                        .rounded_full()
                        .overflow_hidden()
                        .bg(rgba(0xffffff1a))
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(pct as f32 / 100.0))
                                .rounded_full()
                                .bg(AstraTheme::accent_view_once()),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .text_size(px(10.5))
                        .text_color(AstraTheme::text_secondary())
                        .child(div().min_w_0().truncate().child(file_name.to_string()))
                        .child(div().flex_shrink_0().child(time_lbl)),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use astra_core::models::DeliveryState;

    fn sample_vo_message() -> NexusMessage {
        NexusMessage {
            id: "msg_vo_1".into(),
            channel_id: "dm:usr_1_usr_2".into(),
            user_id: "usr_2".into(),
            view_once: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn classify_view_once_card_covers_all_states() {
        let mut msg = sample_vo_message();
        assert_eq!(
            classify_view_once_card(&msg, "usr_1"),
            ViewOnceCardKind::ReadyToOpen
        );

        msg.user_id = "usr_1".into();
        assert_eq!(
            classify_view_once_card(&msg, "usr_1"),
            ViewOnceCardKind::SentPending
        );

        msg.channel_id = "saved:usr_1".into();
        assert_eq!(
            classify_view_once_card(&msg, "usr_1"),
            ViewOnceCardKind::ReadyToOpen
        );

        msg.delivery_state = Some(DeliveryState::Sending);
        assert_eq!(
            classify_view_once_card(&msg, "usr_1"),
            ViewOnceCardKind::Sending
        );

        msg.view_once_consumed = Some(true);
        assert_eq!(
            classify_view_once_card(&msg, "usr_1"),
            ViewOnceCardKind::Consumed
        );
    }

    #[test]
    fn classify_view_once_media_kind_detects_formats() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1];
        assert_eq!(
            classify_view_once_media_kind("application/octet-stream", "secret.bin", Some(&png)),
            ViewOnceMediaKind::Image
        );
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00";
        assert_eq!(
            classify_view_once_media_kind("application/octet-stream", "anim.bin", Some(gif)),
            ViewOnceMediaKind::Image
        );
        assert_eq!(
            classify_view_once_media_kind("audio/wav", "voice_4s.wav", Some(b"RIFF")),
            ViewOnceMediaKind::Audio
        );
        assert_eq!(
            classify_view_once_media_kind("application/octet-stream", "clip.mp4", Some(b"0000")),
            ViewOnceMediaKind::Video
        );
        assert_eq!(
            classify_view_once_media_kind("application/pdf", "doc.pdf", Some(b"%PDF")),
            ViewOnceMediaKind::File
        );
        assert_eq!(
            classify_view_once_media_kind("", "note.txt", None),
            ViewOnceMediaKind::TextOnly
        );
    }

    #[test]
    fn should_use_disk_cache_excludes_e2ee_and_view_once() {
        let plain = NexusAttachment {
            url: "/uploads/photo.png".into(),
            ..Default::default()
        };
        assert!(should_use_disk_cache_for_attachment(&plain, false));
        assert!(!should_use_disk_cache_for_attachment(&plain, true));

        let vo = NexusAttachment {
            url: "/uploads/secret.png".into(),
            view_once: Some(true),
            ..Default::default()
        };
        assert!(!should_use_disk_cache_for_attachment(&vo, false));
        assert!(!should_use_disk_cache_for_attachment(&vo, true));
    }
}
