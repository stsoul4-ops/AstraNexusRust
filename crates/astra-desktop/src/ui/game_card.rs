use std::ops::Range;

use gpui::{
    Context, FontWeight, HighlightStyle, SharedString, StyledText, div, prelude::*, px, rgba,
};

use astra_core::models::TicTacToeGame;

use crate::runtime::{DesktopCoreEvent, TokioBridge};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView};

/// Parses paired `**...**` markdown spans into plain output text and UTF-8 byte ranges for bold rendering.
/// Preserves single `*`, empty `****`/`*****`, unclosed `**`, emojis, and URLs verbatim.
pub fn parse_markdown_bold(input: &str) -> (String, Vec<Range<usize>>) {
    if !input.contains("**") {
        return (input.to_string(), Vec::new());
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut bold_ranges = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];
        let starts_with_url = rest
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
            || rest
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
        if starts_with_url {
            let mut end = i;
            while end < bytes.len() {
                let ch = input[end..].chars().next().unwrap();
                if ch.is_whitespace() || matches!(ch, '<' | '>') {
                    break;
                }
                end += ch.len_utf8();
            }
            out.push_str(&input[i..end]);
            i = end;
            continue;
        }

        if bytes[i] == b'*' {
            let mut run_end = i;
            while run_end < bytes.len() && bytes[run_end] == b'*' {
                run_end += 1;
            }
            let star_count = run_end - i;
            if star_count != 2 {
                out.push_str(&input[i..run_end]);
                i = run_end;
                continue;
            }

            let content_start = i + 2;
            let starts_valid = input[content_start..]
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_whitespace() && ch != '\n' && ch != '\r');

            if starts_valid {
                let mut j = content_start;
                let mut matched = false;
                while j < bytes.len() {
                    if matches!(bytes[j], b'\n' | b'\r') {
                        break;
                    }
                    if bytes[j] == b'*' {
                        let mut close_end = j;
                        while close_end < bytes.len() && bytes[close_end] == b'*' {
                            close_end += 1;
                        }
                        let close_stars = close_end - j;
                        if close_stars == 1 {
                            j = close_end;
                            continue;
                        }
                        if close_stars == 2
                            && !input[content_start..j].ends_with(char::is_whitespace)
                        {
                            let start = out.len();
                            out.push_str(&input[content_start..j]);
                            let end = out.len();
                            bold_ranges.push(start..end);
                            i = close_end;
                            matched = true;
                            break;
                        }
                        // Ambiguous `***`/`****` or whitespace before `**` aborts this candidate
                        // so subsequent valid `**...**` on the same line still parses.
                        break;
                    }
                    let ch = input[j..].chars().next().unwrap();
                    j += ch.len_utf8();
                }
                if matched {
                    continue;
                }
            }

            out.push_str("**");
            i += 2;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, bold_ranges)
}

/// Renders a chat text string with inline bold weights for paired `**...**` spans,
/// inheriting the parent element's font size and text color.
pub fn render_markdown_bold_text(input: &str) -> StyledText {
    let (clean, ranges) = parse_markdown_bold(input);
    if ranges.is_empty() {
        StyledText::new(SharedString::from(clean))
    } else {
        let bold_style = HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        StyledText::new(SharedString::from(clean))
            .with_highlights(ranges.into_iter().map(|r| (r, bold_style)))
    }
}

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

    #[test]
    fn parse_markdown_bold_handles_plain_single_and_asterisk_edge_cases() {
        assert_eq!(
            parse_markdown_bold("Обычный текст 2 * 3 = 6 и *курсив*"),
            ("Обычный текст 2 * 3 = 6 и *курсив*".to_string(), Vec::new())
        );
        assert_eq!(
            parse_markdown_bold("Пустые **** и ***** остаются без изменений"),
            (
                "Пустые **** и ***** остаются без изменений".to_string(),
                Vec::new()
            )
        );
    }

    #[test]
    fn parse_markdown_bold_parses_single_and_multiple_spans() {
        let (clean_ball, ranges_ball) =
            parse_markdown_bold("🔮 Магический шар: **Весьма сомнительно**");
        assert_eq!(clean_ball, "🔮 Магический шар: Весьма сомнительно");
        assert_eq!(ranges_ball.len(), 1);
        assert_eq!(&clean_ball[ranges_ball[0].clone()], "Весьма сомнительно");

        let (clean_coin, ranges_coin) = parse_markdown_bold("🪙 Бросок монетки: **Решка**");
        assert_eq!(clean_coin, "🪙 Бросок монетки: Решка");
        assert_eq!(ranges_coin.len(), 1);
        assert_eq!(&clean_coin[ranges_coin[0].clone()], "Решка");

        let (clean_multi, ranges_multi) =
            parse_markdown_bold("**Arlekin** vs **Durov**: счёт **3:1**");
        assert_eq!(clean_multi, "Arlekin vs Durov: счёт 3:1");
        let extracted: Vec<&str> = ranges_multi
            .iter()
            .map(|r| {
                assert!(clean_multi.is_char_boundary(r.start));
                assert!(clean_multi.is_char_boundary(r.end));
                &clean_multi[r.clone()]
            })
            .collect();
        assert_eq!(extracted, vec!["Arlekin", "Durov", "3:1"]);
    }

    #[test]
    fn parse_markdown_bold_preserves_unclosed_urls_and_emojis() {
        assert_eq!(
            parse_markdown_bold("Незакрытый **текст без пары"),
            ("Незакрытый **текст без пары".to_string(), Vec::new())
        );

        let (clean_rec, ranges_rec) = parse_markdown_bold("Незакрытый **первый и **второй**");
        assert_eq!(clean_rec, "Незакрытый **первый и второй");
        assert_eq!(ranges_rec.len(), 1);
        assert_eq!(&clean_rec[ranges_rec[0].clone()], "второй");

        let (clean_url, ranges_url) =
            parse_markdown_bold("Ссылка https://example.com/a**b**c и **жирный 🎉** *здесь*");
        assert_eq!(
            clean_url,
            "Ссылка https://example.com/a**b**c и жирный 🎉 *здесь*"
        );
        assert_eq!(ranges_url.len(), 1);
        assert_eq!(&clean_url[ranges_url[0].clone()], "жирный 🎉");

        let (clean_mul, ranges_mul) = parse_markdown_bold("2 ** 8 = **2 * 3 = 6**");
        assert_eq!(clean_mul, "2 ** 8 = 2 * 3 = 6");
        assert_eq!(ranges_mul.len(), 1);
        assert_eq!(&clean_mul[ranges_mul[0].clone()], "2 * 3 = 6");
    }
}
