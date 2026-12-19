use gpui::{Context, FontWeight, SharedString, div, prelude::*, px, rgba};

use astra_core::models::TicTacToeGame;

use crate::runtime::{DesktopCoreEvent, TokioBridge};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView};

pub fn normalized_ttt_cell(game: &TicTacToeGame, idx: usize) -> Option<&str> {
    game.board
        .get(idx)
        .and_then(|c| c.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn my_ttt_mark(game: &TicTacToeGame, me_user_id: &str) -> Option<&'static str> {
    if me_user_id.is_empty() {
        return None;
    }
    if game.x_user_id == me_user_id {
        return Some("X");
    }
    let o_id = game.o_user_id.as_deref().map(str::trim).unwrap_or("");
    if o_id == me_user_id || (o_id.is_empty() && game.x_user_id != me_user_id) {
        return Some("O");
    }
    None
}

pub fn can_click_ttt_cell(game: &TicTacToeGame, me_user_id: &str, cell_idx: usize) -> bool {
    let winner = game.winner.as_deref().unwrap_or("");
    if winner.eq_ignore_ascii_case("X")
        || winner.eq_ignore_ascii_case("O")
        || winner.eq_ignore_ascii_case("draw")
    {
        return false;
    }
    if normalized_ttt_cell(game, cell_idx).is_some() {
        return false;
    }
    let Some(my_mark) = my_ttt_mark(game, me_user_id) else {
        return false;
    };
    my_mark.eq_ignore_ascii_case(game.turn.trim())
}

pub fn render_tic_tac_toe_card(
    channel_id: &str,
    message_id: &str,
    game: &TicTacToeGame,
    me_user_id: &str,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let winner = game.winner.as_deref().unwrap_or("");
    let is_x_win = winner.eq_ignore_ascii_case("X");
    let is_o_win = winner.eq_ignore_ascii_case("O");
    let is_won = is_x_win || is_o_win;
    let is_draw = winner.eq_ignore_ascii_case("draw");

    let status_text = if is_won {
        format!("🏆 Победа {}", if is_x_win { "❌" } else { "⭕" })
    } else if is_draw {
        "🤝 Ничья".to_string()
    } else if game.turn.trim().eq_ignore_ascii_case("O") {
        "Ход: ⭕".to_string()
    } else {
        "Ход: ❌".to_string()
    };

    let (st_bg, st_fg) = if is_won {
        (AstraTheme::emerald_soft_bg(), AstraTheme::emerald_text())
    } else if is_draw {
        (AstraTheme::warn_soft_bg(), AstraTheme::warn_text())
    } else {
        (
            AstraTheme::active_channel_bg(),
            AstraTheme::accent_primary_light(),
        )
    };

    let x_name = game
        .x_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Игрок X");
    let o_name = game
        .o_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Ждём 2-го…");

    div()
        .mt_1()
        .w_full()
        .max_w(px(278.0))
        .p_3()
        .rounded(px(16.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(AstraTheme::glass_contour())
        .shadow(AstraTheme::island_shadows())
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(AstraTheme::scaled_px(12.5))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("🎮 Крестики-нолики"),
                )
                .child(
                    div()
                        .px_2()
                        .py(px(2.0))
                        .rounded_full()
                        .bg(st_bg)
                        .text_size(AstraTheme::scaled_px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(st_fg)
                        .child(status_text),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(AstraTheme::scaled_px(11.0))
                .text_color(AstraTheme::text_secondary())
                .child(div().min_w_0().truncate().child(format!("❌ {x_name}")))
                .child(div().min_w_0().truncate().child(format!("⭕ {o_name}"))),
        )
        .child(
            div()
                .grid()
                .grid_cols(3)
                .gap(px(6.0))
                .children((0..9usize).map(|idx| {
                    let mark = normalized_ttt_cell(game, idx);
                    let is_win_cell = game.winning_line.contains(&(idx as u8));
                    let clickable = can_click_ttt_cell(game, me_user_id, idx);

                    let (bg, border, fg) = if is_win_cell {
                        (
                            AstraTheme::emerald_soft_bg(),
                            AstraTheme::accent_e2ee(),
                            AstraTheme::text_primary(),
                        )
                    } else if mark.is_some_and(|m| m.eq_ignore_ascii_case("X")) {
                        (
                            AstraTheme::active_channel_bg(),
                            AstraTheme::accent_primary_light(),
                            AstraTheme::accent_primary_light(),
                        )
                    } else if mark.is_some_and(|m| m.eq_ignore_ascii_case("O")) {
                        (
                            rgba(0x0284c733),
                            rgba(0x38bdf873),
                            AstraTheme::accent_info(),
                        )
                    } else if clickable {
                        (
                            AstraTheme::pill_idle(),
                            AstraTheme::card_border(),
                            AstraTheme::text_muted(),
                        )
                    } else {
                        (
                            AstraTheme::input_recessed(),
                            AstraTheme::divider(),
                            AstraTheme::text_muted(),
                        )
                    };

                    let glyph = match mark {
                        Some(m) if m.eq_ignore_ascii_case("X") => "❌",
                        Some(m) if m.eq_ignore_ascii_case("O") => "⭕",
                        _ => "",
                    };

                    let ch_c = channel_id.to_string();
                    let mid_c = message_id.to_string();
                    let cell_u8 = idx as u8;

                    let mut cell = div()
                        .id(SharedString::from(format!("ttt-{message_id}-{idx}")))
                        .h(px(64.0))
                        .rounded(px(12.0))
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(22.0))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(fg)
                        .child(glyph);

                    if clickable {
                        cell = cell
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(AstraTheme::active_channel_bg())
                                    .border_color(AstraTheme::accent_primary())
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref w) = this.screen {
                                    let eng = w.engine.clone();
                                    let ch = ch_c.clone();
                                    let mid = mid_c.clone();
                                    let tx = cx.global::<TokioBridge>().sender();
                                    cx.global::<TokioBridge>().spawn(async move {
                                        if let Err(err) =
                                            eng.play_tic_tac_toe_move(&ch, &mid, cell_u8).await
                                        {
                                            let _ = tx
                                                .send(DesktopCoreEvent::StatusNotice(format!(
                                                    "Ошибка хода в крестики-нолики: {err}"
                                                )))
                                                .await;
                                        }
                                    });
                                }
                            }));
                    }

                    cell
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_game(o_user_id: Option<&str>, turn: &str, winner: Option<&str>) -> TicTacToeGame {
        TicTacToeGame {
            kind: "ttt".into(),
            board: vec![
                Some("X".into()),
                None,
                Some("".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
            x_user_id: "usr_x".into(),
            x_name: Some("Arlekin".into()),
            o_user_id: o_user_id.map(ToOwned::to_owned),
            o_name: None,
            turn: turn.into(),
            winner: winner.map(ToOwned::to_owned),
            winning_line: Vec::new(),
        }
    }

    #[test]
    fn ttt_eligibility_allows_open_opponent_join_and_blocks_occupied_or_finished() {
        let waiting_for_o = sample_game(None, "O", None);
        assert_eq!(my_ttt_mark(&waiting_for_o, "usr_guest"), Some("O"));
        assert!(!can_click_ttt_cell(&waiting_for_o, "usr_guest", 0)); // occupied by X
        assert!(can_click_ttt_cell(&waiting_for_o, "usr_guest", 2)); // empty string treated as empty
        assert!(!can_click_ttt_cell(&waiting_for_o, "usr_x", 1)); // not X's turn

        let finished = sample_game(Some("usr_o"), "O", Some("X"));
        assert!(!can_click_ttt_cell(&finished, "usr_o", 1));
    }
}
