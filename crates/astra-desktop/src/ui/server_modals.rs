use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Corners, FontWeight, Image, KeyDownEvent, MouseButton, Rgba, SharedString,
    div, prelude::*, px, rgb, rgba,
};

use astra_core::models::{
    ChannelCategory, CreateRoleRequest, CreateServerChannelRequest, InvitePreview, NexusChannel,
    NexusServer, NexusUser, ServerBanRecord, ServerInvite, ServerMember, ServerPermissions,
    ServerRole, UpdateRoleRequest, UpdateServerChannelRequest,
};

use crate::ui::avatar::render_nexus_avatar;
use crate::ui::login::copy_text_to_clipboard;
use crate::ui::prefs::edit_text_on_key_down;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView, lookup_cached_avatar};

pub const ROLE_COLOR_SWATCHES: &[&str] = &[
    "#94a3b8", "#a855f7", "#8b5cf6", "#38bdf8", "#10b981", "#f59e0b", "#ef4444", "#ec4899",
];

pub const INVITE_EXPIRY_PRESETS: &[(Option<u64>, &str)] = &[
    (None, "Бессрочно"),
    (Some(1_800), "30 мин"),
    (Some(43_200), "12 ч"),
    (Some(86_400), "1 день"),
    (Some(604_800), "7 дней"),
];

pub const INVITE_MAX_USES_PRESETS: &[(u32, &str)] = &[
    (0, "∞"),
    (1, "1"),
    (5, "5"),
    (10, "10"),
    (25, "25"),
    (100, "100"),
];

pub fn parse_hex_color_rgba(hex: &str) -> Option<Rgba> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() != 6 {
        return None;
    }
    let val = u32::from_str_radix(clean, 16).ok()?;
    Some(rgb(val))
}

#[derive(Debug, Clone)]
pub enum ServerModalOpOutcome {
    ServerCreated(Box<NexusServer>),
    ServerJoined(Box<NexusServer>),
    InvitePreviewLoaded(InvitePreview),
    ServerUpdated(Box<NexusServer>),
    ServerDeleted,
    ServerLeft,
    CategorySaved(ChannelCategory),
    CategoryDeleted,
    ChannelSaved(Box<NexusChannel>),
    ChannelDeleted,
    RoleCreated(ServerRole),
    RoleUpdated(ServerRole),
    RoleDeleted {
        role_id: String,
    },
    MembersAndBansLoaded {
        server_id: String,
        members: Vec<ServerMember>,
        bans: Vec<ServerBanRecord>,
    },
    MemberRolesUpdated,
    MemberKicked,
    MemberBanned,
    MemberUnbanned {
        user_id: String,
    },
    InvitesLoaded {
        server_id: String,
        invites: Vec<ServerInvite>,
    },
    InviteCreated(ServerInvite),
    InviteRevoked {
        code: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AddServerTab {
    #[default]
    Create,
    JoinByCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddServerInputField {
    ServerName,
    IconUrl,
    InviteCode,
}

#[derive(Debug, Clone, Default)]
pub struct AddServerModalState {
    pub open: bool,
    pub tab: AddServerTab,
    pub active_input: Option<AddServerInputField>,
    pub name_draft: String,
    pub icon_url_draft: String,
    pub invite_code_draft: String,
    pub preview: Option<InvitePreview>,
    pub busy: bool,
    pub uploading_icon: bool,
    pub notice: Option<(bool, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelEditorInputField {
    Name,
}

#[derive(Debug, Clone, Default)]
pub struct ChannelEditorModalState {
    pub open: bool,
    pub server_id: String,
    pub editing_channel_id: Option<String>,
    pub kind: String, // "text" | "voice"
    pub name_draft: String,
    pub category_id: Option<String>,
    pub user_limit: u32,
    pub is_private: bool,
    pub allowed_role_ids: Vec<String>,
    pub active_input: Option<ChannelEditorInputField>,
    pub confirm_delete: bool,
    pub busy: bool,
    pub notice: Option<(bool, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct CategoryEditorModalState {
    pub open: bool,
    pub server_id: String,
    pub editing_category_id: Option<String>,
    pub name_draft: String,
    pub collapsed_default: bool,
    pub input_focused: bool,
    pub confirm_delete: bool,
    pub busy: bool,
    pub notice: Option<(bool, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerSettingsTab {
    #[default]
    General,
    Roles,
    Members,
    Invites,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSettingsInputField {
    ServerName,
    ServerIconUrl,
    RoleName,
    RoleColor,
    MemberSearch,
}

#[derive(Debug, Clone, Default)]
pub struct ServerSettingsModalState {
    pub open: bool,
    pub server_id: String,
    pub tab: ServerSettingsTab,
    pub active_input: Option<ServerSettingsInputField>,
    // General tab
    pub name_draft: String,
    pub icon_url_draft: String,
    pub uploading_icon: bool,
    pub confirm_delete_server: bool,
    pub confirm_leave_server: bool,
    // Roles tab
    pub selected_role_id: Option<String>,
    pub role_name_draft: String,
    pub role_color_draft: String,
    pub role_perms_draft: u64,
    pub role_position_draft: i32,
    pub role_is_everyone: bool,
    // Members tab
    pub member_search: String,
    pub role_picker_user_id: Option<String>,
    pub bans: Vec<ServerBanRecord>,
    pub loading_members: bool,
    // Invites tab
    pub invites: Vec<ServerInvite>,
    pub loading_invites: bool,
    pub invite_expiry_idx: usize,
    pub invite_max_uses_idx: usize,
    pub copied_invite_code: Option<String>,
    // Shared status
    pub busy: bool,
    pub notice: Option<(bool, String)>,
}

impl ServerSettingsModalState {
    pub fn load_role_into_draft(&mut self, role: &ServerRole) {
        self.selected_role_id = Some(role.id.clone());
        self.role_name_draft = role.name.clone();
        self.role_color_draft = role.color.clone();
        self.role_perms_draft = role.permissions_bitmask;
        self.role_position_draft = role.position;
        self.role_is_everyone = role.is_everyone;
    }
}

#[derive(Debug, Clone, Default)]
pub struct ServerUiState {
    pub header_menu_open: bool,
    /// Key: `"{server_id}:{category_id}"` -> `is_collapsed`.
    pub collapsed_categories: HashMap<String, bool>,
    pub add_server_modal: AddServerModalState,
    pub channel_modal: ChannelEditorModalState,
    pub category_modal: CategoryEditorModalState,
    pub settings_modal: ServerSettingsModalState,
}

impl ServerUiState {
    pub fn any_modal_open(&self) -> bool {
        self.add_server_modal.open
            || self.channel_modal.open
            || self.category_modal.open
            || self.settings_modal.open
    }

    pub fn is_category_collapsed(&self, server_id: &str, cat: &ChannelCategory) -> bool {
        let key = format!("{server_id}:{}", cat.id);
        self.collapsed_categories
            .get(&key)
            .copied()
            .unwrap_or(cat.collapsed_default)
    }

    pub fn toggle_category_collapsed(&mut self, server_id: &str, cat: &ChannelCategory) {
        let key = format!("{server_id}:{}", cat.id);
        let cur = self
            .collapsed_categories
            .get(&key)
            .copied()
            .unwrap_or(cat.collapsed_default);
        self.collapsed_categories.insert(key, !cur);
    }

    pub fn close_all_modals(&mut self) {
        self.header_menu_open = false;
        self.add_server_modal.open = false;
        self.channel_modal.open = false;
        self.category_modal.open = false;
        self.settings_modal.open = false;
    }
}

pub enum ServerModalKeyAction {
    NotHandled,
    Changed,
    Closed,
    SubmitAddServer,
    PreviewInvite,
    JoinInvite,
    SubmitChannel,
    SubmitCategory,
    SaveServerGeneral,
    SaveServerRole,
}

impl ServerUiState {
    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> ServerModalKeyAction {
        let key = event.keystroke.key.as_str();

        if self.add_server_modal.open {
            if key == "escape" {
                if !self.add_server_modal.busy {
                    self.add_server_modal.open = false;
                    return ServerModalKeyAction::Closed;
                }
                return ServerModalKeyAction::Changed;
            }
            if key == "enter" && !self.add_server_modal.busy {
                return match self.add_server_modal.tab {
                    AddServerTab::Create => ServerModalKeyAction::SubmitAddServer,
                    AddServerTab::JoinByCode => {
                        if self.add_server_modal.preview.is_some() {
                            ServerModalKeyAction::JoinInvite
                        } else {
                            ServerModalKeyAction::PreviewInvite
                        }
                    }
                };
            }
            match self.add_server_modal.active_input {
                Some(AddServerInputField::ServerName) => {
                    let _ = edit_text_on_key_down(
                        &mut self.add_server_modal.name_draft,
                        event,
                        64,
                        false,
                        cx,
                    );
                }
                Some(AddServerInputField::IconUrl) => {
                    let _ = edit_text_on_key_down(
                        &mut self.add_server_modal.icon_url_draft,
                        event,
                        512,
                        false,
                        cx,
                    );
                }
                Some(AddServerInputField::InviteCode) => {
                    let changed = edit_text_on_key_down(
                        &mut self.add_server_modal.invite_code_draft,
                        event,
                        128,
                        false,
                        cx,
                    );
                    if changed {
                        self.add_server_modal.preview = None;
                    }
                }
                None => {}
            }
            return ServerModalKeyAction::Changed;
        }

        if self.channel_modal.open {
            if key == "escape" {
                if !self.channel_modal.busy {
                    self.channel_modal.open = false;
                    return ServerModalKeyAction::Closed;
                }
                return ServerModalKeyAction::Changed;
            }
            if key == "enter" && !self.channel_modal.busy {
                return ServerModalKeyAction::SubmitChannel;
            }
            if self.channel_modal.active_input == Some(ChannelEditorInputField::Name) {
                let _ =
                    edit_text_on_key_down(&mut self.channel_modal.name_draft, event, 48, false, cx);
            }
            return ServerModalKeyAction::Changed;
        }

        if self.category_modal.open {
            if key == "escape" {
                if !self.category_modal.busy {
                    self.category_modal.open = false;
                    return ServerModalKeyAction::Closed;
                }
                return ServerModalKeyAction::Changed;
            }
            if key == "enter" && !self.category_modal.busy {
                return ServerModalKeyAction::SubmitCategory;
            }
            if self.category_modal.input_focused {
                let _ = edit_text_on_key_down(
                    &mut self.category_modal.name_draft,
                    event,
                    48,
                    false,
                    cx,
                );
            }
            return ServerModalKeyAction::Changed;
        }

        if self.settings_modal.open {
            if key == "escape" {
                if self.settings_modal.confirm_delete_server
                    || self.settings_modal.confirm_leave_server
                {
                    self.settings_modal.confirm_delete_server = false;
                    self.settings_modal.confirm_leave_server = false;
                    return ServerModalKeyAction::Changed;
                }
                if !self.settings_modal.busy {
                    self.settings_modal.open = false;
                    return ServerModalKeyAction::Closed;
                }
                return ServerModalKeyAction::Changed;
            }
            if key == "enter" && !self.settings_modal.busy {
                match self.settings_modal.active_input {
                    Some(
                        ServerSettingsInputField::ServerName
                        | ServerSettingsInputField::ServerIconUrl,
                    ) => return ServerModalKeyAction::SaveServerGeneral,
                    Some(
                        ServerSettingsInputField::RoleName | ServerSettingsInputField::RoleColor,
                    ) => return ServerModalKeyAction::SaveServerRole,
                    _ => {}
                }
            }
            match self.settings_modal.active_input {
                Some(ServerSettingsInputField::ServerName) => {
                    let _ = edit_text_on_key_down(
                        &mut self.settings_modal.name_draft,
                        event,
                        64,
                        false,
                        cx,
                    );
                }
                Some(ServerSettingsInputField::ServerIconUrl) => {
                    let _ = edit_text_on_key_down(
                        &mut self.settings_modal.icon_url_draft,
                        event,
                        512,
                        false,
                        cx,
                    );
                }
                Some(ServerSettingsInputField::RoleName)
                    if !self.settings_modal.role_is_everyone =>
                {
                    let _ = edit_text_on_key_down(
                        &mut self.settings_modal.role_name_draft,
                        event,
                        40,
                        false,
                        cx,
                    );
                }
                Some(ServerSettingsInputField::RoleColor) => {
                    let _ = edit_text_on_key_down(
                        &mut self.settings_modal.role_color_draft,
                        event,
                        7,
                        false,
                        cx,
                    );
                }
                Some(ServerSettingsInputField::MemberSearch) => {
                    let _ = edit_text_on_key_down(
                        &mut self.settings_modal.member_search,
                        event,
                        48,
                        false,
                        cx,
                    );
                }
                _ => {}
            }
            return ServerModalKeyAction::Changed;
        }

        if self.header_menu_open && key == "escape" {
            self.header_menu_open = false;
            return ServerModalKeyAction::Closed;
        }

        ServerModalKeyAction::NotHandled
    }
}

/// Renders a server icon squircle (cached uploaded image or crisp 2-letter monogram).
pub fn render_server_icon_badge(
    server: &NexusServer,
    size_px: f32,
    radius_px: f32,
    is_active: bool,
    avatar_cache: &HashMap<String, Arc<Image>>,
) -> gpui::Div {
    let icon_raw = server.icon_url.trim();
    let cached = (!icon_raw.is_empty())
        .then(|| lookup_cached_avatar(None, icon_raw, avatar_cache))
        .flatten();

    let mut box_el = div()
        .size(px(size_px))
        .flex_shrink_0()
        .rounded(px(radius_px))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center();

    if is_active {
        box_el = box_el
            .bg(AstraTheme::brand_badge_bg())
            .border_1()
            .border_color(rgba(0xc4b5fdaa))
            .shadow(AstraTheme::active_channel_glow());
    } else {
        box_el = box_el
            .bg(rgba(0x161229cc))
            .border_1()
            .border_color(rgba(0xffffff16));
    }

    if let Some(img_arc) = cached {
        box_el.child(
            gpui::img(gpui::ImageSource::Image(img_arc))
                .size_full()
                .object_fit(gpui::ObjectFit::Cover),
        )
    } else {
        box_el.child(
            div()
                .text_size(px((size_px * 0.34).clamp(11.0, 18.0)))
                .font_weight(FontWeight::EXTRA_BOLD)
                .text_color(if is_active {
                    AstraTheme::text_primary()
                } else {
                    AstraTheme::text_light()
                })
                .child(server.abbreviation()),
        )
    }
}

/// Renders the compact vertical Discord-style Server Rail inside the Left Island (`54px` wide).
pub fn render_server_rail(
    servers: &[NexusServer],
    active_server_id: Option<&str>,
    unread_by_server: &HashMap<String, u32>,
    avatar_cache: &HashMap<String, Arc<Image>>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("server-rail-column")
        .w(px(56.0))
        .h_full()
        .flex_shrink_0()
        .py(px(10.0))
        .bg(rgba(0x06050e78))
        .border_r_1()
        .border_color(rgba(0xffffff10))
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .id("server-rail-scroll")
                .w_full()
                .flex_1()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .children(servers.iter().map(|srv| {
                    let sid = srv.id.clone();
                    let is_active = active_server_id == Some(srv.id.as_str());
                    let unread = unread_by_server.get(&srv.id).copied().unwrap_or(0);
                    let radius = if is_active { 13.0 } else { 18.0 };

                    div()
                        .id(SharedString::from(format!("rail-srv-{}", srv.id)))
                        .relative()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_server_on_rail(sid.clone(), cx);
                        }))
                        // Left active / unread pill bar
                        .when(is_active || unread > 0, |row| {
                            row.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .w(px(3.5))
                                    .h(px(if is_active { 22.0 } else { 9.0 }))
                                    .rounded_r(px(4.0))
                                    .bg(if is_active {
                                        AstraTheme::accent_primary_hover()
                                    } else {
                                        AstraTheme::text_light()
                                    }),
                            )
                        })
                        .child(
                            div()
                                .relative()
                                .rounded(px(radius))
                                .hover(|s| s.opacity(0.94))
                                .child(render_server_icon_badge(
                                    srv,
                                    40.0,
                                    radius,
                                    is_active,
                                    avatar_cache,
                                ))
                                .when(unread > 0, |icon_wrap| {
                                    icon_wrap.child(
                                        div()
                                            .absolute()
                                            .top(px(-3.0))
                                            .right(px(-4.0))
                                            .px(px(4.5))
                                            .py(px(1.0))
                                            .rounded_full()
                                            .bg(AstraTheme::accent_danger())
                                            .border_1()
                                            .border_color(rgb(0x090714))
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::EXTRA_BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(if unread > 99 {
                                                "99+".to_string()
                                            } else {
                                                unread.to_string()
                                            }),
                                    )
                                }),
                        )
                }))
                // "+" Create / Join Server button right below the servers list
                .child(
                    div()
                        .w(px(28.0))
                        .h(px(1.0))
                        .my(px(2.0))
                        .bg(rgba(0xffffff14)),
                )
                .child(
                    div()
                        .id("btn-server-rail-add")
                        .size(px(40.0))
                        .rounded(px(18.0))
                        .cursor_pointer()
                        .bg(rgba(0x7c3aed22))
                        .hover(|s| {
                            s.bg(rgba(0x7c3aed44))
                                .rounded(px(13.0))
                                .border_color(rgba(0xc4b5fd99))
                        })
                        .border_1()
                        .border_color(rgba(0xa78bfa48))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(20.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xd8b4fe))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_add_server_modal(AddServerTab::Create, cx);
                        }))
                        .child("+"),
                ),
        )
}

/// Renders the floating Liquid Glass Server Header dropdown menu (`Пригласить людей`, `Создать канал`, etc.).
pub fn render_server_header_dropdown(
    server: &NexusServer,
    me_user_id: &str,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let perms = server.effective_permissions_for(me_user_id);
    let is_owner = server.owner_id == me_user_id;
    let can_invite = is_owner
        || ServerPermissions::has(perms, ServerPermissions::CREATE_INVITE)
        || ServerPermissions::has(perms, ServerPermissions::MANAGE_SERVER);
    let can_manage_channels =
        is_owner || ServerPermissions::has(perms, ServerPermissions::MANAGE_CHANNELS);
    let srv_id = server.id.clone();
    let srv_id_ch = server.id.clone();
    let srv_id_cat = server.id.clone();
    let srv_id_set = server.id.clone();
    let srv_id_leave = server.id.clone();

    type HeaderMenuAction =
        Box<dyn Fn(&mut AstraWorkspaceView, &mut Context<AstraWorkspaceView>) + 'static>;

    let menu_item = |id: &'static str,
                     icon: &'static str,
                     label: &'static str,
                     accent: Option<Rgba>,
                     on_click: HeaderMenuAction,
                     cx: &mut Context<AstraWorkspaceView>| {
        div()
            .id(id)
            .w_full()
            .px(px(10.0))
            .py(px(7.5))
            .rounded(px(9.0))
            .cursor_pointer()
            .hover(|s| s.bg(rgba(0x7c3aed2e)))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                on_click(this, cx);
            }))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(accent.unwrap_or_else(AstraTheme::text_primary))
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(accent.unwrap_or_else(AstraTheme::text_secondary))
                    .child(icon),
            )
    };

    div()
        .id("server-header-dropdown-menu")
        .mx_2()
        .mb_2()
        .p(px(6.0))
        .rounded(px(14.0))
        .bg(rgba(0x0c091ae8))
        .border_1()
        .border_color(rgba(0xa78bfa55))
        .shadow(AstraTheme::island_shadows())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .gap(px(2.0))
        .when(can_invite, |m| {
            let sid = srv_id.clone();
            m.child(menu_item(
                "srv-menu-invite",
                "📨",
                "Пригласить людей",
                Some(rgb(0xc4b5fd)),
                Box::new(move |this, cx| {
                    this.open_server_settings_modal(
                        sid.clone(),
                        ServerSettingsTab::Invites,
                        true,
                        cx,
                    );
                }),
                cx,
            ))
        })
        .when(can_manage_channels, |m| {
            let sid1 = srv_id_ch.clone();
            let sid2 = srv_id_cat.clone();
            m.child(menu_item(
                "srv-menu-create-channel",
                "➕",
                "Создать канал",
                None,
                Box::new(move |this, cx| {
                    this.open_create_channel_modal(sid1.clone(), None, "text", cx);
                }),
                cx,
            ))
            .child(menu_item(
                "srv-menu-create-category",
                "📁",
                "Создать категорию",
                None,
                Box::new(move |this, cx| {
                    this.open_create_category_modal(sid2.clone(), cx);
                }),
                cx,
            ))
        })
        .child(menu_item(
            "srv-menu-settings",
            "⚙️",
            "Настройки сервера",
            None,
            Box::new(move |this, cx| {
                this.open_server_settings_modal(
                    srv_id_set.clone(),
                    ServerSettingsTab::General,
                    false,
                    cx,
                );
            }),
            cx,
        ))
        .when(!is_owner, |m| {
            m.child(div().w_full().h(px(1.0)).my(px(3.0)).bg(rgba(0xffffff12)))
                .child(menu_item(
                    "srv-menu-leave",
                    "🚪",
                    "Покинуть сервер",
                    Some(AstraTheme::danger_text()),
                    Box::new(move |this, cx| {
                        this.trigger_leave_server(srv_id_leave.clone(), cx);
                    }),
                    cx,
                ))
        })
}

fn render_glass_text_input(
    id: &'static str,
    value: &str,
    placeholder: &str,
    focused: bool,
    read_only: bool,
    on_focus: impl Fn(&mut AstraWorkspaceView, &mut Context<AstraWorkspaceView>) + 'static,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let is_empty = value.is_empty();
    div()
        .id(id)
        .w_full()
        .h(px(38.0))
        .px_3()
        .rounded(px(11.0))
        .when(!read_only, |d| d.cursor_text())
        .bg(if read_only {
            rgba(0x08061270)
        } else {
            AstraTheme::input_recessed()
        })
        .border_1()
        .border_color(if focused && !read_only {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .items_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if !read_only {
                    on_focus(this, cx);
                }
            }),
        )
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(px(13.0))
                .text_color(if is_empty {
                    AstraTheme::text_muted()
                } else if read_only {
                    AstraTheme::text_secondary()
                } else {
                    AstraTheme::text_primary()
                })
                .child(if is_empty {
                    placeholder.to_string()
                } else if focused && !read_only {
                    format!("{value}│")
                } else {
                    value.to_string()
                }),
        )
}

fn render_glass_toggle(
    id: SharedString,
    enabled: bool,
    disabled: bool,
    on_toggle: impl Fn(&mut AstraWorkspaceView, &mut Context<AstraWorkspaceView>) + 'static,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w(px(38.0))
        .h(px(21.0))
        .p(px(2.5))
        .flex_shrink_0()
        .rounded_full()
        .when(!disabled, |d| d.cursor_pointer())
        .when(disabled, |d| d.opacity(0.45))
        .bg(if enabled {
            AstraTheme::accent_primary()
        } else {
            rgba(0xffffff22)
        })
        .flex()
        .items_center()
        .when(enabled, |d| d.justify_end())
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            if !disabled {
                on_toggle(this, cx);
            }
        }))
        .child(div().size(px(16.0)).rounded_full().bg(rgb(0xffffff)))
}

fn render_notice_banner(notice: Option<&(bool, String)>) -> Option<gpui::Div> {
    let (ok, text) = notice?;
    Some(
        div()
            .w_full()
            .px_3()
            .py(px(8.0))
            .rounded(px(11.0))
            .bg(if *ok {
                AstraTheme::emerald_soft_bg()
            } else {
                AstraTheme::danger_soft_bg()
            })
            .border_1()
            .border_color(if *ok {
                rgba(0x10b98166)
            } else {
                rgba(0xef444466)
            })
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if *ok {
                AstraTheme::emerald_text()
            } else {
                AstraTheme::danger_text()
            })
            .child(text.clone()),
    )
}

/// Renders the «Создать сервер / Присоединиться по коду» modal.
pub fn render_add_server_modal(
    state: &AddServerModalState,
    avatar_cache: &HashMap<String, Arc<Image>>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let is_create = state.tab == AddServerTab::Create;

    div()
        .id("modal-add-server-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x05040b9e))
        .flex()
        .items_center()
        .justify_center()
        .px_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen
                    && !w.server_ui.add_server_modal.busy
                {
                    w.server_ui.add_server_modal.open = false;
                    cx.notify();
                }
            }),
        )
        .child(
            div()
                .id("modal-add-server-card")
                .relative()
                .w_full()
                .max_w(px(460.0))
                .rounded(px(22.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa5c))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(22.0)),
                    AstraTheme::side_island_glass_params(),
                ))
                // Header
                .child(
                    div()
                        .relative()
                        .px(px(20.0))
                        .pt(px(18.0))
                        .pb(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(16.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(if is_create {
                                            "Создать новый сервер"
                                        } else {
                                            "Присоединиться к серверу"
                                        }),
                                )
                                .child(
                                    div()
                                        .id("btn-close-add-server-modal")
                                        .size(px(28.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen
                                                && !w.server_ui.add_server_modal.busy
                                            {
                                                w.server_ui.add_server_modal.open = false;
                                                cx.notify();
                                            }
                                        }))
                                        .child("✕"),
                                ),
                        )
                        // Segmented switch
                        .child(
                            div()
                                .w_full()
                                .p(px(4.0))
                                .rounded(px(13.0))
                                .bg(rgba(0x080612bd))
                                .border_1()
                                .border_color(rgba(0xffffff14))
                                .flex()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .id("tab-add-srv-create")
                                        .flex_1()
                                        .h(px(34.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .when(is_create, |d| {
                                            d.bg(rgba(0x7c3aed66))
                                                .border_1()
                                                .border_color(rgba(0xc4b5fd88))
                                        })
                                        .when(!is_create, |d| d.hover(|s| s.bg(rgba(0xffffff0c))))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if is_create {
                                            AstraTheme::text_primary()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.server_ui.add_server_modal.tab =
                                                    AddServerTab::Create;
                                                w.server_ui.add_server_modal.active_input =
                                                    Some(AddServerInputField::ServerName);
                                                w.server_ui.add_server_modal.notice = None;
                                                cx.notify();
                                            }
                                        }))
                                        .child("Создать сервер"),
                                )
                                .child(
                                    div()
                                        .id("tab-add-srv-join")
                                        .flex_1()
                                        .h(px(34.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .when(!is_create, |d| {
                                            d.bg(rgba(0x7c3aed66))
                                                .border_1()
                                                .border_color(rgba(0xc4b5fd88))
                                        })
                                        .when(is_create, |d| d.hover(|s| s.bg(rgba(0xffffff0c))))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if !is_create {
                                            AstraTheme::text_primary()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.server_ui.add_server_modal.tab =
                                                    AddServerTab::JoinByCode;
                                                w.server_ui.add_server_modal.active_input =
                                                    Some(AddServerInputField::InviteCode);
                                                w.server_ui.add_server_modal.notice = None;
                                                cx.notify();
                                            }
                                        }))
                                        .child("По коду приглашения"),
                                ),
                        ),
                )
                // Body
                .child(
                    div()
                        .relative()
                        .px(px(20.0))
                        .pb(px(18.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                            d.child(b)
                        })
                        .child(if is_create {
                            let preview_srv = NexusServer {
                                id: "preview".into(),
                                name: if state.name_draft.trim().is_empty() {
                                    "Новый сервер".into()
                                } else {
                                    state.name_draft.clone()
                                },
                                icon_url: state.icon_url_draft.clone(),
                                ..Default::default()
                            };
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(12.0))
                                        .child(render_server_icon_badge(
                                            &preview_srv,
                                            56.0,
                                            16.0,
                                            true,
                                            avatar_cache,
                                        ))
                                        .child(
                                            div()
                                                .flex_1()
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.0))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_light())
                                                        .child("Свой сервер с каналами и ролями"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::text_muted())
                                                        .child("Создаются базовые категории «Текстовые каналы», «Голосовые каналы» и роль @everyone."),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_secondary())
                                                .child("НАЗВАНИЕ СЕРВЕРА"),
                                        )
                                        .child(render_glass_text_input(
                                            "input-create-srv-name",
                                            &state.name_draft,
                                            "Например: КиберБаза",
                                            state.active_input
                                                == Some(AddServerInputField::ServerName),
                                            false,
                                            |this, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.server_ui.add_server_modal.active_input =
                                                        Some(AddServerInputField::ServerName);
                                                    cx.notify();
                                                }
                                            },
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child("ИКОНКА СЕРВЕРА (НЕОБЯЗАТЕЛЬНО)"),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-pick-create-srv-icon")
                                                        .px_2()
                                                        .py(px(3.0))
                                                        .rounded(px(7.0))
                                                        .cursor_pointer()
                                                        .bg(AstraTheme::pill_idle())
                                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                        .text_size(px(11.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(rgb(0xc4b5fd))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.pick_and_upload_server_icon(true, cx);
                                                        }))
                                                        .child(if state.uploading_icon {
                                                            "⏳ Загрузка..."
                                                        } else {
                                                            "📁 Загрузить файл"
                                                        }),
                                                ),
                                        )
                                        .child(render_glass_text_input(
                                            "input-create-srv-icon",
                                            &state.icon_url_draft,
                                            "URL изображения или загрузите файл",
                                            state.active_input
                                                == Some(AddServerInputField::IconUrl),
                                            false,
                                            |this, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.server_ui.add_server_modal.active_input =
                                                        Some(AddServerInputField::IconUrl);
                                                    cx.notify();
                                                }
                                            },
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .id("btn-submit-create-server")
                                        .w_full()
                                        .h(px(38.0))
                                        .mt(px(4.0))
                                        .rounded(px(11.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .shadow(AstraTheme::active_tab_glow())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_create_server_modal(cx);
                                        }))
                                        .child(if state.busy {
                                            "⏳ Создание..."
                                        } else {
                                            "Создать сервер"
                                        }),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_secondary())
                                                .child("КОД ИЛИ ССЫЛКА ПРИГЛАШЕНИЯ"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(8.0))
                                                .child(div().flex_1().child(
                                                    render_glass_text_input(
                                                        "input-join-invite-code",
                                                        &state.invite_code_draft,
                                                        "Например: A7K9M2QX",
                                                        state.active_input
                                                            == Some(
                                                                AddServerInputField::InviteCode,
                                                            ),
                                                        false,
                                                        |this, cx| {
                                                            if let AppScreen::Workspace(ref mut w) =
                                                                this.screen
                                                            {
                                                                w.server_ui
                                                                    .add_server_modal
                                                                    .active_input = Some(
                                                                    AddServerInputField::InviteCode,
                                                                );
                                                                cx.notify();
                                                            }
                                                        },
                                                        cx,
                                                    ),
                                                ))
                                                .child(
                                                    div()
                                                        .id("btn-preview-invite-code")
                                                        .h(px(38.0))
                                                        .px_3()
                                                        .rounded(px(11.0))
                                                        .cursor_pointer()
                                                        .bg(AstraTheme::pill_idle())
                                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                        .border_1()
                                                        .border_color(AstraTheme::divider())
                                                        .flex()
                                                        .items_center()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_primary())
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.trigger_preview_invite_modal(cx);
                                                        }))
                                                        .child("Проверить"),
                                                ),
                                        ),
                                )
                                .when_some(state.preview.as_ref(), |col, prev| {
                                    let mock_srv = NexusServer {
                                        id: prev.server_id.clone(),
                                        name: prev.server_name.clone(),
                                        icon_url: prev.server_icon_url.clone(),
                                        ..Default::default()
                                    };
                                    col.child(
                                        div()
                                            .w_full()
                                            .p_3()
                                            .rounded(px(14.0))
                                            .bg(rgba(0x110d24cc))
                                            .border_1()
                                            .border_color(rgba(0xa78bfa66))
                                            .flex()
                                            .items_center()
                                            .gap(px(12.0))
                                            .child(render_server_icon_badge(
                                                &mock_srv,
                                                46.0,
                                                13.0,
                                                true,
                                                avatar_cache,
                                            ))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(3.0))
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(14.0))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .child(prev.server_name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(AstraTheme::text_secondary())
                                                            .child(format!(
                                                                "● {} в сети  ·  {} участников",
                                                                prev.online_count,
                                                                prev.member_count
                                                            )),
                                                    ),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id("btn-submit-join-invite")
                                        .w_full()
                                        .h(px(38.0))
                                        .mt(px(4.0))
                                        .rounded(px(11.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .shadow(AstraTheme::active_tab_glow())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_join_invite_modal(cx);
                                        }))
                                        .child(if state.busy {
                                            "⏳ Вступление..."
                                        } else if state
                                            .preview
                                            .as_ref()
                                            .is_some_and(|p| p.already_member)
                                        {
                                            "Открыть сервер"
                                        } else {
                                            "Присоединиться к серверу"
                                        }),
                                )
                                .into_any_element()
                        }),
                ),
        )
        .into_any_element()
}

/// Renders the «Создать / Редактировать канал» modal (`text` | `voice`, `user_limit`, `is_private`, `allowed_role_ids`).
pub fn render_channel_editor_modal(
    state: &ChannelEditorModalState,
    server: Option<&NexusServer>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let is_editing = state.editing_channel_id.is_some();
    let is_voice = state.kind == "voice";
    let categories = server.map(|s| s.categories.as_slice()).unwrap_or(&[]);
    let roles: Vec<&ServerRole> = server
        .map(|s| s.roles.iter().filter(|r| !r.is_everyone).collect())
        .unwrap_or_default();

    div()
        .id("modal-channel-editor-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x05040b9e))
        .flex()
        .items_center()
        .justify_center()
        .px_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen
                    && !w.server_ui.channel_modal.busy
                {
                    w.server_ui.channel_modal.open = false;
                    cx.notify();
                }
            }),
        )
        .child(
            div()
                .id("modal-channel-editor-card")
                .relative()
                .w_full()
                .max_w(px(500.0))
                .rounded(px(22.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa5c))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(22.0)),
                    AstraTheme::side_island_glass_params(),
                ))
                // Header
                .child(
                    div()
                        .relative()
                        .px(px(20.0))
                        .pt(px(18.0))
                        .pb(px(12.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(if is_editing {
                                    "Настройки канала"
                                } else {
                                    "Создать канал"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-close-channel-modal")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && !w.server_ui.channel_modal.busy
                                    {
                                        w.server_ui.channel_modal.open = false;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .id("channel-editor-scroll")
                        .relative()
                        .max_h(px(470.0))
                        .overflow_y_scroll()
                        .px(px(20.0))
                        .pb(px(18.0))
                        .flex()
                        .flex_col()
                        .gap(px(13.0))
                        .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                            d.child(b)
                        })
                        // Channel type selector (only when creating)
                        .when(!is_editing, |col| {
                            col.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("ТИП КАНАЛА"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("btn-ch-type-text")
                                                    .flex_1()
                                                    .py(px(9.0))
                                                    .px_3()
                                                    .rounded(px(11.0))
                                                    .cursor_pointer()
                                                    .bg(if !is_voice {
                                                        rgba(0x7c3aed4d)
                                                    } else {
                                                        rgba(0xffffff0a)
                                                    })
                                                    .border_1()
                                                    .border_color(if !is_voice {
                                                        rgba(0xc4b5fd99)
                                                    } else {
                                                        AstraTheme::divider()
                                                    })
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.server_ui.channel_modal.kind =
                                                                "text".into();
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child("#  Текстовый канал"),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-ch-type-voice")
                                                    .flex_1()
                                                    .py(px(9.0))
                                                    .px_3()
                                                    .rounded(px(11.0))
                                                    .cursor_pointer()
                                                    .bg(if is_voice {
                                                        rgba(0x7c3aed4d)
                                                    } else {
                                                        rgba(0xffffff0a)
                                                    })
                                                    .border_1()
                                                    .border_color(if is_voice {
                                                        rgba(0xc4b5fd99)
                                                    } else {
                                                        AstraTheme::divider()
                                                    })
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.server_ui.channel_modal.kind =
                                                                "voice".into();
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child("🔊  Голосовой канал"),
                                            ),
                                    ),
                            )
                        })
                        // Channel name
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("НАЗВАНИЕ КАНАЛА"),
                                )
                                .child(render_glass_text_input(
                                    "input-channel-editor-name",
                                    &state.name_draft,
                                    if is_voice {
                                        "Например: Игровая комната"
                                    } else {
                                        "например: новости"
                                    },
                                    state.active_input == Some(ChannelEditorInputField::Name),
                                    false,
                                    |this, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.server_ui.channel_modal.active_input =
                                                Some(ChannelEditorInputField::Name);
                                            cx.notify();
                                        }
                                    },
                                    cx,
                                )),
                        )
                        // Category selector chips
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("КАТЕГОРИЯ"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(6.0))
                                        .child({
                                            let active_none = state.category_id.is_none();
                                            div()
                                                .id("ch-cat-chip-none")
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(9.0))
                                                .cursor_pointer()
                                                .bg(if active_none {
                                                    rgba(0x7c3aed55)
                                                } else {
                                                    rgba(0xffffff0c)
                                                })
                                                .border_1()
                                                .border_color(if active_none {
                                                    rgba(0xc4b5fd99)
                                                } else {
                                                    AstraTheme::divider()
                                                })
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.server_ui.channel_modal.category_id =
                                                            None;
                                                        cx.notify();
                                                    }
                                                }))
                                                .child("Без категории")
                                        })
                                        .children(categories.iter().map(|cat| {
                                            let cid = cat.id.clone();
                                            let active =
                                                state.category_id.as_deref() == Some(cat.id.as_str());
                                            div()
                                                .id(SharedString::from(format!(
                                                    "ch-cat-chip-{}",
                                                    cat.id
                                                )))
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(9.0))
                                                .cursor_pointer()
                                                .bg(if active {
                                                    rgba(0x7c3aed55)
                                                } else {
                                                    rgba(0xffffff0c)
                                                })
                                                .border_1()
                                                .border_color(if active {
                                                    rgba(0xc4b5fd99)
                                                } else {
                                                    AstraTheme::divider()
                                                })
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.server_ui.channel_modal.category_id =
                                                            Some(cid.clone());
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(cat.name.clone())
                                        })),
                                ),
                        )
                        // Voice channel user_limit controls
                        .when(is_voice, |col| {
                            let cur_lim = state.user_limit;
                            col.child(
                                div()
                                    .p_3()
                                    .rounded(px(13.0))
                                    .bg(rgba(0x0b0818aa))
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .child("Лимит участников голосового канала"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py(px(2.0))
                                                    .rounded(px(7.0))
                                                    .bg(rgba(0x7c3aed38))
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0xddd6fe))
                                                    .child(if cur_lim == 0 {
                                                        "Без лимита (∞)".to_string()
                                                    } else {
                                                        format!("00 / {cur_lim:02}")
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.0))
                                            .children([0u32, 2, 4, 5, 10, 25].into_iter().map(
                                                |preset| {
                                                    let active = cur_lim == preset;
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "ch-ulim-preset-{preset}"
                                                        )))
                                                        .px(px(9.0))
                                                        .py(px(4.0))
                                                        .rounded(px(8.0))
                                                        .cursor_pointer()
                                                        .bg(if active {
                                                            rgba(0x7c3aed66)
                                                        } else {
                                                            rgba(0xffffff0e)
                                                        })
                                                        .border_1()
                                                        .border_color(if active {
                                                            rgba(0xc4b5fd99)
                                                        } else {
                                                            AstraTheme::divider()
                                                        })
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(AstraTheme::text_primary())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let AppScreen::Workspace(
                                                                    ref mut w,
                                                                ) = this.screen
                                                                {
                                                                    w.server_ui
                                                                        .channel_modal
                                                                        .user_limit = preset;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child(if preset == 0 {
                                                            "∞".to_string()
                                                        } else {
                                                            preset.to_string()
                                                        })
                                                },
                                            ))
                                            .child(
                                                div()
                                                    .ml_auto()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(4.0))
                                                    .child(
                                                        div()
                                                            .id("btn-ch-ulim-dec")
                                                            .size(px(26.0))
                                                            .rounded(px(7.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::pill_idle())
                                                            .hover(|s| {
                                                                s.bg(AstraTheme::pill_hover())
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    if let AppScreen::Workspace(
                                                                        ref mut w,
                                                                    ) = this.screen
                                                                    {
                                                                        w.server_ui
                                                                            .channel_modal
                                                                            .user_limit = w
                                                                            .server_ui
                                                                            .channel_modal
                                                                            .user_limit
                                                                            .saturating_sub(1);
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                            .child("−"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("btn-ch-ulim-inc")
                                                            .size(px(26.0))
                                                            .rounded(px(7.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::pill_idle())
                                                            .hover(|s| {
                                                                s.bg(AstraTheme::pill_hover())
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    if let AppScreen::Workspace(
                                                                        ref mut w,
                                                                    ) = this.screen
                                                                    {
                                                                        w.server_ui
                                                                            .channel_modal
                                                                            .user_limit = (w
                                                                            .server_ui
                                                                            .channel_modal
                                                                            .user_limit
                                                                            + 1)
                                                                            .min(99);
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                            .child("+"),
                                                    ),
                                            ),
                                    ),
                            )
                        })
                        // Private channel toggle + allowed roles
                        .child(
                            div()
                                .p_3()
                                .rounded(px(13.0))
                                .bg(rgba(0x0b0818aa))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_primary())
                                                        .child("🔒 Приватный канал"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::text_muted())
                                                        .child("Доступен только выбранным ролям и администраторам"),
                                                ),
                                        )
                                        .child(render_glass_toggle(
                                            "toggle-channel-private".into(),
                                            state.is_private,
                                            false,
                                            |this, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.server_ui.channel_modal.is_private =
                                                        !w.server_ui.channel_modal.is_private;
                                                    cx.notify();
                                                }
                                            },
                                            cx,
                                        )),
                                )
                                .when(state.is_private, |pbox| {
                                    if roles.is_empty() {
                                        pbox.child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(AstraTheme::text_muted())
                                                .child("На сервере пока нет дополнительных ролей — канал будет виден владельцу и администраторам."),
                                        )
                                    } else {
                                        pbox.child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(6.0))
                                                .children(roles.into_iter().map(|role| {
                                                    let rid = role.id.clone();
                                                    let checked = state
                                                        .allowed_role_ids
                                                        .iter()
                                                        .any(|x| x == &role.id);
                                                    let dot_col = parse_hex_color_rgba(&role.color)
                                                        .unwrap_or_else(
                                                            AstraTheme::accent_primary_light,
                                                        );
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "ch-priv-role-{}",
                                                            role.id
                                                        )))
                                                        .px(px(10.0))
                                                        .py(px(5.0))
                                                        .rounded(px(9.0))
                                                        .cursor_pointer()
                                                        .bg(if checked {
                                                            rgba(0x7c3aed4f)
                                                        } else {
                                                            rgba(0xffffff0a)
                                                        })
                                                        .border_1()
                                                        .border_color(if checked {
                                                            rgba(0xc4b5fdaa)
                                                        } else {
                                                            AstraTheme::divider()
                                                        })
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let AppScreen::Workspace(
                                                                    ref mut w,
                                                                ) = this.screen
                                                                {
                                                                    let list = &mut w
                                                                        .server_ui
                                                                        .channel_modal
                                                                        .allowed_role_ids;
                                                                    if let Some(pos) = list
                                                                        .iter()
                                                                        .position(|x| x == &rid)
                                                                    {
                                                                        list.remove(pos);
                                                                    } else {
                                                                        list.push(rid.clone());
                                                                    }
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .size(px(8.0))
                                                                .rounded_full()
                                                                .bg(dot_col),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(
                                                                    AstraTheme::text_primary(),
                                                                )
                                                                .child(format!(
                                                                    "{}{}",
                                                                    if checked { "✓ " } else { "" },
                                                                    role.name
                                                                )),
                                                        )
                                                })),
                                        )
                                    }
                                }),
                        )
                        // Footer buttons
                        .child(
                            div()
                                .pt_1()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(if is_editing {
                                    div()
                                        .id("btn-delete-server-channel")
                                        .h(px(36.0))
                                        .px_3()
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::danger_soft_bg())
                                        .hover(|s| s.bg(rgba(0xef444455)))
                                        .border_1()
                                        .border_color(rgba(0xef444477))
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::danger_text())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_delete_channel_from_modal(cx);
                                        }))
                                        .child(if state.confirm_delete {
                                            "Подтвердить удаление"
                                        } else {
                                            "Удалить канал"
                                        })
                                        .into_any_element()
                                } else {
                                    div().into_any_element()
                                })
                                .child(
                                    div()
                                        .id("btn-submit-channel-editor")
                                        .h(px(36.0))
                                        .px(px(18.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .shadow(AstraTheme::active_tab_glow())
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_channel_editor_modal(cx);
                                        }))
                                        .child(if state.busy {
                                            "⏳ Сохранение..."
                                        } else if is_editing {
                                            "Сохранить"
                                        } else {
                                            "Создать канал"
                                        }),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

/// Renders the «Создать / Изменить категорию» modal.
pub fn render_category_editor_modal(
    state: &CategoryEditorModalState,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let is_editing = state.editing_category_id.is_some();

    div()
        .id("modal-category-editor-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x05040b9e))
        .flex()
        .items_center()
        .justify_center()
        .px_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen
                    && !w.server_ui.category_modal.busy
                {
                    w.server_ui.category_modal.open = false;
                    cx.notify();
                }
            }),
        )
        .child(
            div()
                .id("modal-category-editor-card")
                .relative()
                .w_full()
                .max_w(px(420.0))
                .rounded(px(22.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa5c))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(22.0)),
                    AstraTheme::side_island_glass_params(),
                ))
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(if is_editing {
                                    "Настройки категории"
                                } else {
                                    "Создать категорию"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-close-category-modal")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && !w.server_ui.category_modal.busy
                                    {
                                        w.server_ui.category_modal.open = false;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                    d.child(div().relative().child(b))
                })
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("НАЗВАНИЕ КАТЕГОРИИ"),
                        )
                        .child(render_glass_text_input(
                            "input-category-name",
                            &state.name_draft,
                            "Например: Игровые комнаты",
                            state.input_focused,
                            false,
                            |this, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.server_ui.category_modal.input_focused = true;
                                    cx.notify();
                                }
                            },
                            cx,
                        )),
                )
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_light())
                                .child("Свёрнута по умолчанию"),
                        )
                        .child(render_glass_toggle(
                            "toggle-cat-collapsed".into(),
                            state.collapsed_default,
                            false,
                            |this, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.server_ui.category_modal.collapsed_default =
                                        !w.server_ui.category_modal.collapsed_default;
                                    cx.notify();
                                }
                            },
                            cx,
                        )),
                )
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(if is_editing {
                            div()
                                .id("btn-delete-category")
                                .h(px(36.0))
                                .px_3()
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(rgba(0xef444455)))
                                .border_1()
                                .border_color(rgba(0xef444477))
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_delete_category_from_modal(cx);
                                }))
                                .child(if state.confirm_delete {
                                    "Подтвердить удаление"
                                } else {
                                    "Удалить категорию"
                                })
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        })
                        .child(
                            div()
                                .id("btn-submit-category")
                                .h(px(36.0))
                                .px(px(18.0))
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .shadow(AstraTheme::active_tab_glow())
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.submit_category_editor_modal(cx);
                                }))
                                .child(if state.busy {
                                    "⏳ Сохранение..."
                                } else if is_editing {
                                    "Сохранить"
                                } else {
                                    "Создать"
                                }),
                        ),
                ),
        )
        .into_any_element()
}

/// Renders the 4-tab «Настройки сервера» modal (`Общее`, `Роли и права`, `Участники`, `Приглашения`).
pub fn render_server_settings_modal(
    state: &ServerSettingsModalState,
    server: &NexusServer,
    me_user_id: &str,
    users_map: &HashMap<String, NexusUser>,
    online_ids: &HashSet<String>,
    avatar_cache: &HashMap<String, Arc<Image>>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let my_perms = server.effective_permissions_for(me_user_id);
    let my_top_pos = server.highest_role_position_for(me_user_id);
    let is_owner = server.owner_id == me_user_id;
    let can_manage_server =
        is_owner || ServerPermissions::has(my_perms, ServerPermissions::MANAGE_SERVER);
    let can_manage_roles =
        is_owner || ServerPermissions::has(my_perms, ServerPermissions::MANAGE_ROLES);
    let can_kick = is_owner || ServerPermissions::has(my_perms, ServerPermissions::KICK_MEMBERS);
    let can_ban = is_owner || ServerPermissions::has(my_perms, ServerPermissions::BAN_MEMBERS);
    let can_invite =
        can_manage_server || ServerPermissions::has(my_perms, ServerPermissions::CREATE_INVITE);

    let render_nav_tab = |id: &'static str,
                          tab: ServerSettingsTab,
                          label: &'static str,
                          cx: &mut Context<AstraWorkspaceView>| {
        let active = state.tab == tab;
        div()
            .id(id)
            .w_full()
            .px_3()
            .py(px(8.5))
            .rounded(px(10.0))
            .cursor_pointer()
            .bg(if active {
                AstraTheme::active_channel_bg()
            } else {
                rgba(0x00000000)
            })
            .when(active, |d| d.shadow(AstraTheme::active_channel_glow()))
            .when(!active, |d| d.hover(|s| s.bg(AstraTheme::hover_row())))
            .text_size(px(13.0))
            .font_weight(if active {
                FontWeight::BOLD
            } else {
                FontWeight::SEMIBOLD
            })
            .text_color(if active {
                AstraTheme::text_primary()
            } else {
                AstraTheme::text_secondary()
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.switch_server_settings_tab(tab, cx);
            }))
            .child(label)
    };

    let tab_content: AnyElement = match state.tab {
        ServerSettingsTab::General => {
            let preview_srv = NexusServer {
                id: server.id.clone(),
                name: if state.name_draft.trim().is_empty() {
                    server.name.clone()
                } else {
                    state.name_draft.clone()
                },
                icon_url: state.icon_url_draft.clone(),
                ..Default::default()
            };
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .child(
                    div()
                        .text_size(px(17.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("Общие настройки сервера"),
                )
                .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                    d.child(b)
                })
                .child(
                    div()
                        .p_4()
                        .rounded(px(16.0))
                        .bg(rgba(0x0a0717aa))
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .items_center()
                        .gap(px(16.0))
                        .child(render_server_icon_badge(
                            &preview_srv,
                            68.0,
                            18.0,
                            true,
                            avatar_cache,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("НАЗВАНИЕ СЕРВЕРА"),
                                )
                                .child(render_glass_text_input(
                                    "input-srv-settings-name",
                                    &state.name_draft,
                                    "Название сервера",
                                    state.active_input
                                        == Some(ServerSettingsInputField::ServerName),
                                    !can_manage_server,
                                    |this, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.server_ui.settings_modal.active_input =
                                                Some(ServerSettingsInputField::ServerName);
                                            cx.notify();
                                        }
                                    },
                                    cx,
                                )),
                        ),
                )
                .child(
                    div()
                        .p_4()
                        .rounded(px(16.0))
                        .bg(rgba(0x0a0717aa))
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("ИКОНКА СЕРВЕРА"),
                                )
                                .when(can_manage_server, |hdr| {
                                    hdr.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .when(!state.icon_url_draft.trim().is_empty(), |r| {
                                                r.child(
                                                    div()
                                                        .id("btn-clear-srv-icon")
                                                        .px_2()
                                                        .py(px(3.0))
                                                        .rounded(px(7.0))
                                                        .cursor_pointer()
                                                        .bg(AstraTheme::danger_soft_bg())
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::danger_text())
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if let AppScreen::Workspace(ref mut w) =
                                                                this.screen
                                                            {
                                                                w.server_ui
                                                                    .settings_modal
                                                                    .icon_url_draft
                                                                    .clear();
                                                                cx.notify();
                                                            }
                                                        }))
                                                        .child("Сбросить"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id("btn-upload-srv-settings-icon")
                                                    .px_2()
                                                    .py(px(3.0))
                                                    .rounded(px(7.0))
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::pill_idle())
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xc4b5fd))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pick_and_upload_server_icon(false, cx);
                                                    }))
                                                    .child(if state.uploading_icon {
                                                        "⏳ Загрузка..."
                                                    } else {
                                                        "📁 Загрузить иконку"
                                                    }),
                                            ),
                                    )
                                }),
                        )
                        .child(render_glass_text_input(
                            "input-srv-settings-icon",
                            &state.icon_url_draft,
                            "Пусто — отображается монограмма сервера",
                            state.active_input == Some(ServerSettingsInputField::ServerIconUrl),
                            !can_manage_server,
                            |this, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.server_ui.settings_modal.active_input =
                                        Some(ServerSettingsInputField::ServerIconUrl);
                                    cx.notify();
                                }
                            },
                            cx,
                        )),
                )
                .when(can_manage_server, |col| {
                    col.child(
                        div()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("btn-save-server-general")
                                    .h(px(36.0))
                                    .px(px(18.0))
                                    .rounded(px(10.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .shadow(AstraTheme::active_tab_glow())
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_server_general_settings(cx);
                                    }))
                                    .child(if state.busy {
                                        "⏳ Сохранение..."
                                    } else {
                                        "Сохранить изменения"
                                    }),
                            ),
                    )
                })
                // Owner Danger Zone: Delete Server / Non-owner: Leave Server
                .child(
                    div()
                        .mt_2()
                        .p_4()
                        .rounded(px(16.0))
                        .bg(rgba(0x240b1566))
                        .border_1()
                        .border_color(rgba(0xef444455))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::danger_text())
                                        .child(if is_owner {
                                            "Удаление сервера"
                                        } else {
                                            "Выход с сервера"
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .child(if is_owner {
                                            "Безвозвратно удалит сервер, все его категории, каналы, роли и приглашения."
                                        } else {
                                            "Вы покинете этот сервер и сможете вернуться только по новому приглашению."
                                        }),
                                ),
                        )
                        .child(if is_owner {
                            let srv_id = server.id.clone();
                            div()
                                .id("btn-owner-delete-server")
                                .h(px(34.0))
                                .px_3()
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::accent_danger())
                                .hover(|s| s.bg(rgb(0xf87171)))
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_owner_delete_server(srv_id.clone(), cx);
                                }))
                                .child(if state.confirm_delete_server {
                                    "Подтвердить удаление!"
                                } else {
                                    "Удалить сервер"
                                })
                                .into_any_element()
                        } else {
                            let srv_id = server.id.clone();
                            div()
                                .id("btn-settings-leave-server")
                                .h(px(34.0))
                                .px_3()
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(AstraTheme::accent_danger()))
                                .border_1()
                                .border_color(rgba(0xef444477))
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_leave_server(srv_id.clone(), cx);
                                }))
                                .child("Покинуть сервер")
                                .into_any_element()
                        }),
                )
                .into_any_element()
        }

        ServerSettingsTab::Roles => {
            let mut sorted_roles: Vec<&ServerRole> = server.roles.iter().collect();
            sorted_roles.sort_by(|a, b| {
                a.is_everyone
                    .cmp(&b.is_everyone)
                    .then_with(|| b.position.cmp(&a.position))
            });
            let selected_role = state
                .selected_role_id
                .as_deref()
                .and_then(|id| sorted_roles.iter().copied().find(|r| r.id == id))
                .or_else(|| sorted_roles.first().copied());
            let can_edit_selected = can_manage_roles
                && selected_role.is_some_and(|r| {
                    is_owner || r.is_everyone || r.position < my_top_pos
                });

            div()
                .h_full()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(17.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("Роли и права доступа"),
                        )
                        .when(can_manage_roles, |hdr| {
                            hdr.child(
                                div()
                                    .id("btn-create-server-role")
                                    .h(px(32.0))
                                    .px_3()
                                    .rounded(px(9.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_create_server_role(cx);
                                    }))
                                    .child("+ Создать роль"),
                            )
                        }),
                )
                .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                    d.child(b)
                })
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .gap(px(12.0))
                        // Left roles list
                        .child(
                            div()
                                .id("server-roles-list-scroll")
                                .w(px(185.0))
                                .flex_shrink_0()
                                .h_full()
                                .overflow_y_scroll()
                                .p_2()
                                .rounded(px(14.0))
                                .bg(rgba(0x090714aa))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .children(sorted_roles.iter().copied().map(|role| {
                                    let rid = role.id.clone();
                                    let active = selected_role.is_some_and(|s| s.id == role.id);
                                    let dot_col = parse_hex_color_rgba(&role.color)
                                        .unwrap_or_else(AstraTheme::text_muted);
                                    div()
                                        .id(SharedString::from(format!("srv-role-item-{}", role.id)))
                                        .w_full()
                                        .px(px(10.0))
                                        .py(px(7.0))
                                        .rounded(px(9.0))
                                        .cursor_pointer()
                                        .bg(if active {
                                            rgba(0x7c3aed4d)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .when(!active, |d| {
                                            d.hover(|s| s.bg(AstraTheme::hover_row()))
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_role_in_settings(rid.clone(), cx);
                                        }))
                                        .child(div().size(px(9.0)).rounded_full().bg(dot_col))
                                        .child(
                                            div()
                                                .flex_1()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(if active {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(AstraTheme::text_primary())
                                                .child(role.name.clone()),
                                        )
                                })),
                        )
                        // Right role editor & 12 permission switches
                        .child(
                            div()
                                .id("server-role-perms-scroll")
                                .flex_1()
                                .h_full()
                                .overflow_y_scroll()
                                .p_3()
                                .rounded(px(14.0))
                                .bg(rgba(0x090714aa))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child("НАЗВАНИЕ РОЛИ"),
                                                )
                                                .child(render_glass_text_input(
                                                    "input-srv-role-name",
                                                    &state.role_name_draft,
                                                    "Название роли",
                                                    state.active_input
                                                        == Some(
                                                            ServerSettingsInputField::RoleName,
                                                        ),
                                                    state.role_is_everyone || !can_edit_selected,
                                                    |this, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.server_ui
                                                                .settings_modal
                                                                .active_input = Some(
                                                                ServerSettingsInputField::RoleName,
                                                            );
                                                            cx.notify();
                                                        }
                                                    },
                                                    cx,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .w(px(116.0))
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child("ЦВЕТ (HEX)"),
                                                )
                                                .child(render_glass_text_input(
                                                    "input-srv-role-color",
                                                    &state.role_color_draft,
                                                    "#a855f7",
                                                    state.active_input
                                                        == Some(
                                                            ServerSettingsInputField::RoleColor,
                                                        ),
                                                    !can_edit_selected,
                                                    |this, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.server_ui
                                                                .settings_modal
                                                                .active_input = Some(
                                                                ServerSettingsInputField::RoleColor,
                                                            );
                                                            cx.notify();
                                                        }
                                                    },
                                                    cx,
                                                )),
                                        ),
                                )
                                // Color swatches
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .children(ROLE_COLOR_SWATCHES.iter().enumerate().map(
                                            |(idx, hex)| {
                                                let col = parse_hex_color_rgba(hex)
                                                    .unwrap_or_else(AstraTheme::accent_primary);
                                                let selected = state
                                                    .role_color_draft
                                                    .eq_ignore_ascii_case(hex);
                                                let hex_str = (*hex).to_string();
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "role-swatch-{idx}"
                                                    )))
                                                    .size(px(22.0))
                                                    .rounded_full()
                                                    .when(can_edit_selected, |d| {
                                                        d.cursor_pointer()
                                                    })
                                                    .bg(col)
                                                    .border_2()
                                                    .border_color(if selected {
                                                        rgb(0xffffff)
                                                    } else {
                                                        rgba(0x00000044)
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if can_edit_selected
                                                            && let AppScreen::Workspace(ref mut w) =
                                                                this.screen
                                                        {
                                                            w.server_ui
                                                                .settings_modal
                                                                .role_color_draft = hex_str.clone();
                                                            cx.notify();
                                                        }
                                                    }))
                                            },
                                        )),
                                )
                                // All 12 Permission Bitmask Switches
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .children(ServerPermissions::ALL_SPECS.iter().map(
                                            |&(flag, title, desc)| {
                                                let enabled =
                                                    (state.role_perms_draft & flag) == flag;
                                                let actor_holds = is_owner
                                                    || ServerPermissions::has(my_perms, flag);
                                                let disabled = !can_edit_selected || !actor_holds;
                                                div()
                                                    .w_full()
                                                    .px_3()
                                                    .py(px(8.0))
                                                    .rounded(px(11.0))
                                                    .bg(rgba(0xffffff07))
                                                    .border_1()
                                                    .border_color(rgba(0xffffff0f))
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_3()
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .flex()
                                                            .flex_col()
                                                            .gap(px(1.5))
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(
                                                                        AstraTheme::text_primary(),
                                                                    )
                                                                    .child(title),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.5))
                                                                    .text_color(
                                                                        AstraTheme::text_muted(),
                                                                    )
                                                                    .child(desc),
                                                            ),
                                                    )
                                                    .child(render_glass_toggle(
                                                        SharedString::from(format!(
                                                            "toggle-perm-{flag}"
                                                        )),
                                                        enabled,
                                                        disabled,
                                                        move |this, cx| {
                                                            if let AppScreen::Workspace(ref mut w) =
                                                                this.screen
                                                            {
                                                                w.server_ui
                                                                    .settings_modal
                                                                    .role_perms_draft ^= flag;
                                                                cx.notify();
                                                            }
                                                        },
                                                        cx,
                                                    ))
                                            },
                                        )),
                                )
                                .when(can_edit_selected, |col| {
                                    col.child(
                                        div()
                                            .pt_1()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(if !state.role_is_everyone {
                                                div()
                                                    .id("btn-delete-selected-role")
                                                    .h(px(34.0))
                                                    .px_3()
                                                    .rounded(px(9.0))
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::danger_soft_bg())
                                                    .hover(|s| s.bg(rgba(0xef444455)))
                                                    .border_1()
                                                    .border_color(rgba(0xef444477))
                                                    .flex()
                                                    .items_center()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::danger_text())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_delete_selected_server_role(
                                                            cx,
                                                        );
                                                    }))
                                                    .child("Удалить роль")
                                                    .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            })
                                            .child(
                                                div()
                                                    .id("btn-save-selected-role")
                                                    .h(px(34.0))
                                                    .px(px(16.0))
                                                    .rounded(px(9.0))
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::accent_primary())
                                                    .hover(|s| {
                                                        s.bg(AstraTheme::accent_primary_hover())
                                                    })
                                                    .shadow(AstraTheme::active_tab_glow())
                                                    .flex()
                                                    .items_center()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.submit_save_selected_server_role(cx);
                                                    }))
                                                    .child(if state.busy {
                                                        "⏳ Сохранение..."
                                                    } else {
                                                        "Сохранить роль"
                                                    }),
                                            ),
                                    )
                                }),
                        ),
                )
                .into_any_element()
        }

        ServerSettingsTab::Members => {
            let needle = state.member_search.trim().to_lowercase();
            let assignable_roles: Vec<&ServerRole> = server
                .roles
                .iter()
                .filter(|r| !r.is_everyone)
                .collect();
            let filtered_members: Vec<&ServerMember> = server
                .members
                .iter()
                .filter(|m| {
                    if needle.is_empty() {
                        return true;
                    }
                    let u = m.user.as_ref().or_else(|| users_map.get(&m.user_id));
                    let disp = m.effective_name(u).to_lowercase();
                    let uname = u.map(|x| x.username.to_lowercase()).unwrap_or_default();
                    disp.contains(&needle) || uname.contains(&needle)
                })
                .collect();

            div()
                .h_full()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(17.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(format!("Участники сервера ({})", server.members.len())),
                        ),
                )
                .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                    d.child(b)
                })
                .child(render_glass_text_input(
                    "input-srv-member-search",
                    &state.member_search,
                    "Поиск по имени или @username...",
                    state.active_input == Some(ServerSettingsInputField::MemberSearch),
                    false,
                    |this, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.server_ui.settings_modal.active_input =
                                Some(ServerSettingsInputField::MemberSearch);
                            cx.notify();
                        }
                    },
                    cx,
                ))
                .child(
                    div()
                        .id("server-members-settings-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .children(filtered_members.into_iter().map(|mem| {
                            let uid = mem.user_id.clone();
                            let u_opt = mem.user.as_ref().or_else(|| users_map.get(&uid));
                            let disp = mem.effective_name(u_opt).to_string();
                            let handle = u_opt
                                .map(|u| format!("@{}", u.username))
                                .unwrap_or_default();
                            let raw_av = u_opt
                                .and_then(|u| {
                                    u.custom_avatar_url
                                        .as_deref()
                                        .filter(|s| !s.trim().is_empty())
                                        .or(Some(u.avatar.as_str()))
                                })
                                .unwrap_or("🦊");
                            let cached_av = lookup_cached_avatar(u_opt, raw_av, avatar_cache);
                            let is_online = online_ids.contains(&uid);
                            let member_is_owner = server.owner_id == uid;
                            let member_top_pos = server.highest_role_position_for(&uid);
                            let can_moderate_member = uid != me_user_id
                                && !member_is_owner
                                && (is_owner || my_top_pos > member_top_pos);
                            let can_edit_member_roles = can_manage_roles
                                && (is_owner || uid == me_user_id || my_top_pos > member_top_pos);
                            let picker_open =
                                state.role_picker_user_id.as_deref() == Some(uid.as_str());

                            let uid_toggle_picker = uid.clone();
                            let uid_kick = uid.clone();
                            let uid_ban = uid.clone();

                            div()
                                .p_3()
                                .rounded(px(13.0))
                                .bg(rgba(0x090714aa))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .flex()
                                                .items_center()
                                                .gap(px(10.0))
                                                .child(render_nexus_avatar(
                                                    36.0,
                                                    &uid,
                                                    raw_av,
                                                    &disp,
                                                    cached_av,
                                                    true,
                                                    is_online,
                                                    false,
                                                ))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .flex()
                                                        .flex_col()
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap(px(6.0))
                                                                .child(
                                                                    div()
                                                                        .truncate()
                                                                        .text_size(px(13.0))
                                                                        .font_weight(
                                                                            FontWeight::BOLD,
                                                                        )
                                                                        .text_color(
                                                                            AstraTheme::text_primary(),
                                                                        )
                                                                        .child(disp),
                                                                )
                                                                .when(member_is_owner, |r| {
                                                                    r.child(
                                                                        div()
                                                                            .px(px(6.0))
                                                                            .py(px(1.5))
                                                                            .rounded_full()
                                                                            .bg(rgba(0xf59e0b2e))
                                                                            .text_size(px(10.0))
                                                                            .font_weight(
                                                                                FontWeight::BOLD,
                                                                            )
                                                                            .text_color(rgb(
                                                                                0xfcd34d,
                                                                            ))
                                                                            .child("👑 Владелец"),
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .text_color(
                                                                    AstraTheme::text_muted(),
                                                                )
                                                                .child(handle),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .when(
                                                    can_edit_member_roles
                                                        && !assignable_roles.is_empty(),
                                                    |row| {
                                                        row.child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "btn-mem-roles-{uid}"
                                                                )))
                                                                .px(px(9.0))
                                                                .py(px(4.5))
                                                                .rounded(px(8.0))
                                                                .cursor_pointer()
                                                                .bg(if picker_open {
                                                                    rgba(0x7c3aed55)
                                                                } else {
                                                                    AstraTheme::pill_idle()
                                                                })
                                                                .hover(|s| {
                                                                    s.bg(AstraTheme::pill_hover())
                                                                })
                                                                .border_1()
                                                                .border_color(AstraTheme::divider())
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(rgb(0xddd6fe))
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        if let AppScreen::Workspace(
                                                                            ref mut w,
                                                                        ) = this.screen
                                                                        {
                                                                            if w.server_ui
                                                                                .settings_modal
                                                                                .role_picker_user_id
                                                                                .as_deref()
                                                                                == Some(
                                                                                    uid_toggle_picker
                                                                                        .as_str(),
                                                                                )
                                                                            {
                                                                                w.server_ui
                                                                                    .settings_modal
                                                                                    .role_picker_user_id =
                                                                                    None;
                                                                            } else {
                                                                                w.server_ui
                                                                                    .settings_modal
                                                                                    .role_picker_user_id =
                                                                                    Some(
                                                                                        uid_toggle_picker
                                                                                            .clone(),
                                                                                    );
                                                                            }
                                                                            cx.notify();
                                                                        }
                                                                    },
                                                                ))
                                                                .child("+ Роли"),
                                                        )
                                                    },
                                                )
                                                .when(can_kick && can_moderate_member, |row| {
                                                    row.child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "btn-mem-kick-{uid}"
                                                            )))
                                                            .px(px(9.0))
                                                            .py(px(4.5))
                                                            .rounded(px(8.0))
                                                            .cursor_pointer()
                                                            .bg(rgba(0xf59e0b22))
                                                            .hover(|s| s.bg(rgba(0xf59e0b3d)))
                                                            .border_1()
                                                            .border_color(rgba(0xf59e0b55))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(AstraTheme::warn_text())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.trigger_kick_server_member(
                                                                        uid_kick.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Кик"),
                                                    )
                                                })
                                                .when(can_ban && can_moderate_member, |row| {
                                                    row.child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "btn-mem-ban-{uid}"
                                                            )))
                                                            .px(px(9.0))
                                                            .py(px(4.5))
                                                            .rounded(px(8.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::danger_soft_bg())
                                                            .hover(|s| s.bg(rgba(0xef444455)))
                                                            .border_1()
                                                            .border_color(rgba(0xef444466))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(AstraTheme::danger_text())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.trigger_ban_server_member(
                                                                        uid_ban.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Бан"),
                                                    )
                                                }),
                                        ),
                                )
                                // Current role chips or expandable role toggles
                                .when(!mem.role_ids.is_empty() || picker_open, |card| {
                                    let roles_to_show: Vec<&ServerRole> = if picker_open {
                                        assignable_roles.clone()
                                    } else {
                                        assignable_roles
                                            .iter()
                                            .copied()
                                            .filter(|r| mem.role_ids.contains(&r.id))
                                            .collect()
                                    };
                                    card.child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(5.0))
                                            .children(roles_to_show.into_iter().map(|role| {
                                                let has_role = mem.role_ids.contains(&role.id);
                                                let can_toggle_this = can_edit_member_roles
                                                    && (is_owner || role.position < my_top_pos);
                                                let dot_col = parse_hex_color_rgba(&role.color)
                                                    .unwrap_or_else(
                                                        AstraTheme::accent_primary_light,
                                                    );
                                                let target_uid = uid.clone();
                                                let target_rid = role.id.clone();
                                                let current_rids = mem.role_ids.clone();

                                                div()
                                                    .id(SharedString::from(format!(
                                                        "mem-role-chip-{}-{}",
                                                        uid, role.id
                                                    )))
                                                    .px(px(8.0))
                                                    .py(px(3.0))
                                                    .rounded_full()
                                                    .when(can_toggle_this, |d| d.cursor_pointer())
                                                    .bg(if has_role {
                                                        rgba(0x7c3aed3d)
                                                    } else {
                                                        rgba(0xffffff0a)
                                                    })
                                                    .border_1()
                                                    .border_color(if has_role {
                                                        rgba(0xc4b5fd88)
                                                    } else {
                                                        AstraTheme::divider()
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if !can_toggle_this {
                                                                return;
                                                            }
                                                            let mut next = current_rids.clone();
                                                            if let Some(pos) = next
                                                                .iter()
                                                                .position(|x| x == &target_rid)
                                                            {
                                                                next.remove(pos);
                                                            } else {
                                                                next.push(target_rid.clone());
                                                            }
                                                            this.trigger_set_member_roles(
                                                                target_uid.clone(),
                                                                next,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .size(px(7.0))
                                                            .rounded_full()
                                                            .bg(dot_col),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .child(if picker_open {
                                                                format!(
                                                                    "{} {}",
                                                                    if has_role {
                                                                        "✓"
                                                                    } else {
                                                                        "+"
                                                                    },
                                                                    role.name
                                                                )
                                                            } else if can_toggle_this {
                                                                format!("{} ×", role.name)
                                                            } else {
                                                                role.name.clone()
                                                            }),
                                                    )
                                            })),
                                    )
                                })
                        }))
                        // Server bans list (if actor has BAN_MEMBERS and bans exist)
                        .when(can_ban && !state.bans.is_empty(), |col| {
                            col.child(
                                div()
                                    .mt_2()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(AstraTheme::divider())
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .child(format!(
                                                "Заблокированные на сервере ({})",
                                                state.bans.len()
                                            )),
                                    )
                                    .children(state.bans.iter().map(|ban| {
                                        let buid = ban.user_id.clone();
                                        let bname = ban
                                            .user
                                            .as_ref()
                                            .map(|u| {
                                                format!(
                                                    "{} (@{})",
                                                    u.effective_display_name(),
                                                    u.username
                                                )
                                            })
                                            .unwrap_or_else(|| ban.user_id.clone());
                                        div()
                                            .px_3()
                                            .py(px(7.0))
                                            .rounded(px(10.0))
                                            .bg(rgba(0x220a1477))
                                            .border_1()
                                            .border_color(rgba(0xef444444))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(AstraTheme::text_light())
                                                    .child(bname),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-unban-{}",
                                                        ban.user_id
                                                    )))
                                                    .px_2()
                                                    .py(px(4.0))
                                                    .rounded(px(7.0))
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::emerald_soft_bg())
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::emerald_text())
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.trigger_unban_server_member(
                                                                buid.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("Разбанить"),
                                            )
                                    })),
                            )
                        }),
                )
                .into_any_element()
        }

        ServerSettingsTab::Invites => div()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .text_size(px(17.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::text_primary())
                    .child("Приглашения на сервер"),
            )
            .when_some(render_notice_banner(state.notice.as_ref()), |d, b| {
                d.child(b)
            })
            .when(can_invite, |col| {
                col.child(
                    div()
                        .p_3()
                        .rounded(px(14.0))
                        .bg(rgba(0x0a0717bb))
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_secondary())
                                                .child("Срок:"),
                                        )
                                        .children(
                                            INVITE_EXPIRY_PRESETS.iter().enumerate().map(
                                                |(idx, &(_, label))| {
                                                    let active = state.invite_expiry_idx == idx;
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "inv-exp-chip-{idx}"
                                                        )))
                                                        .px(px(8.0))
                                                        .py(px(3.5))
                                                        .rounded(px(7.0))
                                                        .cursor_pointer()
                                                        .bg(if active {
                                                            rgba(0x7c3aed66)
                                                        } else {
                                                            rgba(0xffffff0c)
                                                        })
                                                        .text_size(px(11.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(AstraTheme::text_primary())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let AppScreen::Workspace(
                                                                    ref mut w,
                                                                ) = this.screen
                                                                {
                                                                    w.server_ui
                                                                        .settings_modal
                                                                        .invite_expiry_idx = idx;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child(label)
                                                },
                                            ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_secondary())
                                                .child("Лимит:"),
                                        )
                                        .children(
                                            INVITE_MAX_USES_PRESETS.iter().enumerate().map(
                                                |(idx, &(_, label))| {
                                                    let active = state.invite_max_uses_idx == idx;
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "inv-uses-chip-{idx}"
                                                        )))
                                                        .px(px(8.0))
                                                        .py(px(3.5))
                                                        .rounded(px(7.0))
                                                        .cursor_pointer()
                                                        .bg(if active {
                                                            rgba(0x7c3aed66)
                                                        } else {
                                                            rgba(0xffffff0c)
                                                        })
                                                        .text_size(px(11.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(AstraTheme::text_primary())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let AppScreen::Workspace(
                                                                    ref mut w,
                                                                ) = this.screen
                                                                {
                                                                    w.server_ui
                                                                        .settings_modal
                                                                        .invite_max_uses_idx = idx;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child(label)
                                                },
                                            ),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .child(
                                    div()
                                        .id("btn-generate-server-invite")
                                        .h(px(34.0))
                                        .px(px(14.0))
                                        .rounded(px(9.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .shadow(AstraTheme::active_tab_glow())
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_create_server_invite(cx);
                                        }))
                                        .child(if state.busy {
                                            "⏳ Создание..."
                                        } else {
                                            "➕ Создать код приглашения"
                                        }),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .id("server-invites-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .when(state.invites.is_empty(), |col| {
                        col.child(
                            div()
                                .p_4()
                                .rounded(px(13.0))
                                .bg(rgba(0x09071488))
                                .text_xs()
                                .text_color(AstraTheme::text_muted())
                                .child(if state.loading_invites {
                                    "Загрузка приглашений..."
                                } else {
                                    "Активных приглашений пока нет. Создайте код выше и отправьте друзьям."
                                }),
                        )
                    })
                    .children(state.invites.iter().map(|inv| {
                        let code_copy = inv.code.clone();
                        let code_revoke = inv.code.clone();
                        let copied =
                            state.copied_invite_code.as_deref() == Some(inv.code.as_str());
                        let uses_label = if inv.max_uses == 0 {
                            format!("Использовано: {} / ∞", inv.uses)
                        } else {
                            format!("Использовано: {} / {}", inv.uses, inv.max_uses)
                        };
                        let exp_label = match inv.expires_at {
                            Some(ts) if ts > 0 => {
                                let now_ms = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(ts);
                                format!(
                                    "До {}",
                                    astra_core::time::format_local_header_timestamp(ts, now_ms)
                                )
                            }
                            _ => "Бессрочно".to_string(),
                        };

                        div()
                            .p_3()
                            .rounded(px(13.0))
                            .bg(rgba(0x090714aa))
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .px(px(9.0))
                                                    .py(px(3.0))
                                                    .rounded(px(7.0))
                                                    .bg(rgba(0x7c3aed33))
                                                    .border_1()
                                                    .border_color(rgba(0xa78bfa66))
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::EXTRA_BOLD)
                                                    .text_color(rgb(0xede9fe))
                                                    .child(inv.code.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .child(uses_label),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(AstraTheme::text_muted())
                                            .child(format!(
                                                "Автор: {}  ·  {}",
                                                inv.creator_name, exp_label
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-copy-inv-{}",
                                                inv.code
                                            )))
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(if copied {
                                                AstraTheme::emerald_soft_bg()
                                            } else {
                                                AstraTheme::pill_idle()
                                            })
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .border_1()
                                            .border_color(AstraTheme::divider())
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if copied {
                                                AstraTheme::emerald_text()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                copy_text_to_clipboard(&code_copy, cx);
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.server_ui
                                                        .settings_modal
                                                        .copied_invite_code =
                                                        Some(code_copy.clone());
                                                    cx.notify();
                                                }
                                            }))
                                            .child(if copied {
                                                "✓ Скопировано"
                                            } else {
                                                "📋 Копировать"
                                            }),
                                    )
                                    .when(can_invite, |row| {
                                        row.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-revoke-inv-{}",
                                                    inv.code
                                                )))
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(8.0))
                                                .cursor_pointer()
                                                .bg(AstraTheme::danger_soft_bg())
                                                .hover(|s| s.bg(rgba(0xef444455)))
                                                .border_1()
                                                .border_color(rgba(0xef444466))
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::danger_text())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_revoke_server_invite(
                                                        code_revoke.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("Отозвать"),
                                        )
                                    }),
                            )
                    })),
            )
            .into_any_element(),
    };

    div()
        .id("modal-server-settings-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x05040ba6))
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen
                    && !w.server_ui.settings_modal.busy
                {
                    w.server_ui.settings_modal.open = false;
                    cx.notify();
                }
            }),
        )
        .child(
            div()
                .id("modal-server-settings-card")
                .relative()
                .w_full()
                .max_w(px(820.0))
                .h(px(560.0))
                .max_h_full()
                .rounded(px(24.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa5c))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(24.0)),
                    AstraTheme::side_island_glass_params(),
                ))
                // Left Settings Sidebar
                .child(
                    div()
                        .relative()
                        .w(px(200.0))
                        .flex_shrink_0()
                        .h_full()
                        .p_4()
                        .bg(rgba(0x070511a8))
                        .border_r_1()
                        .border_color(rgba(0xffffff12))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .px_2()
                                        .pb_2()
                                        .mb_1()
                                        .border_b_1()
                                        .border_color(AstraTheme::divider())
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_muted())
                                        .child(server.name.to_uppercase()),
                                )
                                .child(render_nav_tab(
                                    "srv-set-tab-general",
                                    ServerSettingsTab::General,
                                    "⚙️  Общее",
                                    cx,
                                ))
                                .child(render_nav_tab(
                                    "srv-set-tab-roles",
                                    ServerSettingsTab::Roles,
                                    "🛡️  Роли и права",
                                    cx,
                                ))
                                .child(render_nav_tab(
                                    "srv-set-tab-members",
                                    ServerSettingsTab::Members,
                                    "👥  Участники",
                                    cx,
                                ))
                                .child(render_nav_tab(
                                    "srv-set-tab-invites",
                                    ServerSettingsTab::Invites,
                                    "📨  Приглашения",
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .id("btn-close-server-settings")
                                .w_full()
                                .py(px(8.0))
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && !w.server_ui.settings_modal.busy
                                    {
                                        w.server_ui.settings_modal.open = false;
                                        cx.notify();
                                    }
                                }))
                                .child("✕ Закрыть (Esc)"),
                        ),
                )
                // Right Tab Content
                .child(
                    div()
                        .id("server-settings-tab-content-scroll")
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .p(px(22.0))
                        .overflow_y_scroll()
                        .child(tab_content),
                ),
        )
        .into_any_element()
}

pub fn build_create_channel_req(state: &ChannelEditorModalState) -> CreateServerChannelRequest {
    CreateServerChannelRequest {
        name: state.name_draft.trim().to_string(),
        kind: state.kind.clone(),
        category_id: state.category_id.clone(),
        position: None,
        user_limit: if state.kind == "voice" {
            state.user_limit
        } else {
            0
        },
        is_private: state.is_private,
        allowed_role_ids: if state.is_private {
            state.allowed_role_ids.clone()
        } else {
            Vec::new()
        },
    }
}

pub fn build_update_channel_req(state: &ChannelEditorModalState) -> UpdateServerChannelRequest {
    UpdateServerChannelRequest {
        name: Some(state.name_draft.trim().to_string()),
        category_id: Some(state.category_id.clone()),
        position: None,
        user_limit: (state.kind == "voice").then_some(state.user_limit),
        is_private: Some(state.is_private),
        allowed_role_ids: Some(if state.is_private {
            state.allowed_role_ids.clone()
        } else {
            Vec::new()
        }),
    }
}

pub fn build_create_role_req() -> CreateRoleRequest {
    CreateRoleRequest {
        name: "Новая роль".to_string(),
        color: "#a855f7".to_string(),
        permissions_bitmask: ServerPermissions::DEFAULT_EVERYONE,
        position: None,
    }
}

pub fn build_update_role_req(state: &ServerSettingsModalState) -> UpdateRoleRequest {
    UpdateRoleRequest {
        name: (!state.role_is_everyone).then(|| state.role_name_draft.trim().to_string()),
        color: Some(state.role_color_draft.trim().to_string()),
        permissions_bitmask: Some(state.role_perms_draft),
        position: (!state.role_is_everyone).then_some(state.role_position_draft),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_collapse_respects_default_and_toggles_per_server() {
        let mut ui = ServerUiState::default();
        let cat_open = ChannelCategory {
            id: "cat_text".into(),
            server_id: "srv_1".into(),
            name: "Текстовые каналы".into(),
            position: 0,
            collapsed_default: false,
        };
        let cat_folded = ChannelCategory {
            id: "cat_archive".into(),
            server_id: "srv_1".into(),
            name: "Архив".into(),
            position: 1,
            collapsed_default: true,
        };

        assert!(!ui.is_category_collapsed("srv_1", &cat_open));
        assert!(ui.is_category_collapsed("srv_1", &cat_folded));

        ui.toggle_category_collapsed("srv_1", &cat_open);
        assert!(ui.is_category_collapsed("srv_1", &cat_open));
        assert!(!ui.is_category_collapsed("srv_2", &cat_open));

        ui.toggle_category_collapsed("srv_1", &cat_folded);
        assert!(!ui.is_category_collapsed("srv_1", &cat_folded));
    }

    #[test]
    fn channel_request_builders_strip_roles_on_public_and_zero_limit_on_text() {
        let text_state = ChannelEditorModalState {
            kind: "text".into(),
            name_draft: "  secret-room  ".into(),
            category_id: Some("cat_1".into()),
            user_limit: 12,
            is_private: false,
            allowed_role_ids: vec!["role_vip".into()],
            ..Default::default()
        };
        let req = build_create_channel_req(&text_state);
        assert_eq!(req.name, "secret-room");
        assert_eq!(req.user_limit, 0);
        assert!(!req.is_private);
        assert!(req.allowed_role_ids.is_empty());

        let voice_state = ChannelEditorModalState {
            kind: "voice".into(),
            name_draft: "VIP Voice".into(),
            category_id: Some("cat_v".into()),
            user_limit: 10,
            is_private: true,
            allowed_role_ids: vec!["role_vip".into()],
            ..Default::default()
        };
        let v_req = build_create_channel_req(&voice_state);
        assert_eq!(v_req.user_limit, 10);
        assert!(v_req.is_private);
        assert_eq!(v_req.allowed_role_ids, vec!["role_vip".to_string()]);
    }

    #[test]
    fn hex_color_parser_accepts_six_digit_hex_and_rejects_invalid() {
        assert!(parse_hex_color_rgba("#a855f7").is_some());
        assert!(parse_hex_color_rgba("10b981").is_some());
        assert!(parse_hex_color_rgba("#fff").is_none());
        assert!(parse_hex_color_rgba("#zzzzzz").is_none());
    }
}
