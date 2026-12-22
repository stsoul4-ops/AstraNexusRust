use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, FontWeight, ImageSource, LineCap, LineJoin, MouseButton, ObjectFit,
    PathBuilder, PathStyle, Pixels, RenderImage, SharedString, StrokeOptions, div, img, point,
    prelude::*, px, rgba,
};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, DynamicImage, Frame, ImageDecoder};

use astra_core::models::{
    CustomEmojiItem, GifItem, StickerItem, StickerPack, canonicalize_gif_full_url,
    ensure_gif_preview_url, normalize_and_dedup_favorite_gifs, normalize_gif_favorite_key,
};

use crate::ui::prefs::record_recent_emoji;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView, LiveWorkspaceState};

pub const MAX_PICKER_RENDER_IMAGES: usize = 48;
pub const PICKER_STICKER_MAX_DIM: u32 = 128;
pub const PICKER_STICKER_MAX_FRAMES: usize = 32;
pub const PICKER_STICKER_MAX_BYTES: usize = 2 * 1024 * 1024;
pub const PICKER_GIF_MAX_DIM: u32 = 200;
pub const PICKER_GIF_MAX_FRAMES: usize = 40;
pub const PICKER_GIF_MAX_BYTES: usize = 3 * 1024 * 1024;
pub const GIF_SEARCH_DEBOUNCE_MS: u64 = 270;
const MIN_PICKER_FRAME_DELAY_MS: u32 = 20;
const DEFAULT_PICKER_FRAME_DELAY_MS: u32 = 100;
const MAX_PICKER_FRAME_DELAY_MS: u32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaPickerTab {
    #[default]
    Emoji,
    Stickers,
    Gif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GifPickerSubTab {
    #[default]
    Trending,
    Favorites,
}

#[derive(Debug, Clone)]
pub struct ChatGifContextMenuState {
    pub gif: GifItem,
    pub anchor_pos: gpui::Point<Pixels>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmojiCategoryId {
    #[default]
    Smileys,
    Gestures,
    Hearts,
    Animals,
    Food,
    Games,
    Objects,
    Server,
}

impl EmojiCategoryId {
    pub fn standard_categories() -> &'static [EmojiCategoryId] {
        &[
            EmojiCategoryId::Smileys,
            EmojiCategoryId::Gestures,
            EmojiCategoryId::Hearts,
            EmojiCategoryId::Animals,
            EmojiCategoryId::Food,
            EmojiCategoryId::Games,
            EmojiCategoryId::Objects,
        ]
    }

    pub fn icon(self) -> &'static str {
        match self {
            EmojiCategoryId::Smileys => "😀",
            EmojiCategoryId::Gestures => "👋",
            EmojiCategoryId::Hearts => "❤️",
            EmojiCategoryId::Animals => "🐱",
            EmojiCategoryId::Food => "🍕",
            EmojiCategoryId::Games => "🎮",
            EmojiCategoryId::Objects => "💻",
            EmojiCategoryId::Server => "⚡",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            EmojiCategoryId::Smileys => "Смайлы",
            EmojiCategoryId::Gestures => "Жесты",
            EmojiCategoryId::Hearts => "Сердца",
            EmojiCategoryId::Animals => "Звери",
            EmojiCategoryId::Food => "Еда",
            EmojiCategoryId::Games => "Игры",
            EmojiCategoryId::Objects => "Техника",
            EmojiCategoryId::Server => "Сервер",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmojiEntry {
    pub glyph: &'static str,
    pub category: EmojiCategoryId,
    pub keywords: &'static str,
}

pub const EMOJI_CATALOG: &[EmojiEntry] = &[
    // Smileys
    EmojiEntry {
        glyph: "😀",
        category: EmojiCategoryId::Smileys,
        keywords: "smile happy grin улыбка радость смех",
    },
    EmojiEntry {
        glyph: "😄",
        category: EmojiCategoryId::Smileys,
        keywords: "smile happy laugh веселый улыбка",
    },
    EmojiEntry {
        glyph: "😁",
        category: EmojiCategoryId::Smileys,
        keywords: "grin teeth зубы улыбка ухмылка",
    },
    EmojiEntry {
        glyph: "😆",
        category: EmojiCategoryId::Smileys,
        keywords: "laugh haha lol хаха ржач",
    },
    EmojiEntry {
        glyph: "😅",
        category: EmojiCategoryId::Smileys,
        keywords: "sweat nervous уф неловко",
    },
    EmojiEntry {
        glyph: "😂",
        category: EmojiCategoryId::Smileys,
        keywords: "joy tears laugh lol слезы смех ржач орать",
    },
    EmojiEntry {
        glyph: "🤣",
        category: EmojiCategoryId::Smileys,
        keywords: "rofl laugh lol катаюсь смех ржач",
    },
    EmojiEntry {
        glyph: "😊",
        category: EmojiCategoryId::Smileys,
        keywords: "blush warm smile мило стесняюсь улыбка",
    },
    EmojiEntry {
        glyph: "😇",
        category: EmojiCategoryId::Smileys,
        keywords: "angel halo ангел нимб",
    },
    EmojiEntry {
        glyph: "🙂",
        category: EmojiCategoryId::Smileys,
        keywords: "slight smile ок ладно улыбка",
    },
    EmojiEntry {
        glyph: "🙃",
        category: EmojiCategoryId::Smileys,
        keywords: "upside down сарказм перевернутый",
    },
    EmojiEntry {
        glyph: "😉",
        category: EmojiCategoryId::Smileys,
        keywords: "wink подмигнуть",
    },
    EmojiEntry {
        glyph: "😌",
        category: EmojiCategoryId::Smileys,
        keywords: "relieved calm покой облегчение",
    },
    EmojiEntry {
        glyph: "😍",
        category: EmojiCategoryId::Smileys,
        keywords: "heart eyes love влюблен глаза сердечки",
    },
    EmojiEntry {
        glyph: "🥰",
        category: EmojiCategoryId::Smileys,
        keywords: "hearts love cute мило любовь сердечки",
    },
    EmojiEntry {
        glyph: "😘",
        category: EmojiCategoryId::Smileys,
        keywords: "kiss поцелуй чмок",
    },
    EmojiEntry {
        glyph: "😋",
        category: EmojiCategoryId::Smileys,
        keywords: "yum вкусно язык",
    },
    EmojiEntry {
        glyph: "😜",
        category: EmojiCategoryId::Smileys,
        keywords: "wink tongue дразнить язык",
    },
    EmojiEntry {
        glyph: "🤪",
        category: EmojiCategoryId::Smileys,
        keywords: "crazy zany безумие псих",
    },
    EmojiEntry {
        glyph: "🤨",
        category: EmojiCategoryId::Smileys,
        keywords: "raised eyebrow сомнение бровь",
    },
    EmojiEntry {
        glyph: "🧐",
        category: EmojiCategoryId::Smileys,
        keywords: "monocle inspect монокль анализ",
    },
    EmojiEntry {
        glyph: "🤓",
        category: EmojiCategoryId::Smileys,
        keywords: "nerd geek очки ботан заучка",
    },
    EmojiEntry {
        glyph: "😎",
        category: EmojiCategoryId::Smileys,
        keywords: "cool sunglasses крутой очки",
    },
    EmojiEntry {
        glyph: "🥳",
        category: EmojiCategoryId::Smileys,
        keywords: "party celebrate праздник туса др",
    },
    EmojiEntry {
        glyph: "😏",
        category: EmojiCategoryId::Smileys,
        keywords: "smirk ухмылка",
    },
    EmojiEntry {
        glyph: "😒",
        category: EmojiCategoryId::Smileys,
        keywords: "unamused недоволен скучно",
    },
    EmojiEntry {
        glyph: "🙄",
        category: EmojiCategoryId::Smileys,
        keywords: "eye roll закатил глаза",
    },
    EmojiEntry {
        glyph: "😔",
        category: EmojiCategoryId::Smileys,
        keywords: "pensive sad грустно печаль",
    },
    EmojiEntry {
        glyph: "😴",
        category: EmojiCategoryId::Smileys,
        keywords: "sleep zzz спать сон",
    },
    EmojiEntry {
        glyph: "🤯",
        category: EmojiCategoryId::Smileys,
        keywords: "mind blown взрыв мозга шок",
    },
    EmojiEntry {
        glyph: "😳",
        category: EmojiCategoryId::Smileys,
        keywords: "flushed shock стыдно краснею шок",
    },
    EmojiEntry {
        glyph: "🥺",
        category: EmojiCategoryId::Smileys,
        keywords: "pleading puppy прошу пожалуйста милые глаза",
    },
    EmojiEntry {
        glyph: "😢",
        category: EmojiCategoryId::Smileys,
        keywords: "cry sad tear слеза плачу грусть",
    },
    EmojiEntry {
        glyph: "😭",
        category: EmojiCategoryId::Smileys,
        keywords: "sob cry loud рыдаю плачу горе",
    },
    EmojiEntry {
        glyph: "😤",
        category: EmojiCategoryId::Smileys,
        keywords: "huff angry фыркать злость",
    },
    EmojiEntry {
        glyph: "😡",
        category: EmojiCategoryId::Smileys,
        keywords: "angry mad rage злость гнев ярость",
    },
    EmojiEntry {
        glyph: "🤬",
        category: EmojiCategoryId::Smileys,
        keywords: "cursing swear мат ругань",
    },
    EmojiEntry {
        glyph: "😱",
        category: EmojiCategoryId::Smileys,
        keywords: "scream fear шок страх ужас",
    },
    EmojiEntry {
        glyph: "🤔",
        category: EmojiCategoryId::Smileys,
        keywords: "thinking hmm думаю хмм вопрос",
    },
    EmojiEntry {
        glyph: "🫡",
        category: EmojiCategoryId::Smileys,
        keywords: "salute honor честь отдал",
    },
    EmojiEntry {
        glyph: "🤫",
        category: EmojiCategoryId::Smileys,
        keywords: "shhh quiet тихо секрет тсс",
    },
    EmojiEntry {
        glyph: "🫠",
        category: EmojiCategoryId::Smileys,
        keywords: "melting плавлюсь кринж",
    },
    EmojiEntry {
        glyph: "🤡",
        category: EmojiCategoryId::Smileys,
        keywords: "clown клоун цирк",
    },
    EmojiEntry {
        glyph: "💀",
        category: EmojiCategoryId::Smileys,
        keywords: "skull dead rip череп умер смешно",
    },
    EmojiEntry {
        glyph: "👻",
        category: EmojiCategoryId::Smileys,
        keywords: "ghost призрак привидение",
    },
    EmojiEntry {
        glyph: "👾",
        category: EmojiCategoryId::Smileys,
        keywords: "alien invader пришелец игра пиксель",
    },
    // Gestures
    EmojiEntry {
        glyph: "👍",
        category: EmojiCategoryId::Gestures,
        keywords: "thumbs up like ok класс лайк добро",
    },
    EmojiEntry {
        glyph: "👎",
        category: EmojiCategoryId::Gestures,
        keywords: "thumbs down dislike дизлайк плохо",
    },
    EmojiEntry {
        glyph: "👌",
        category: EmojiCategoryId::Gestures,
        keywords: "ok perfect супер ок отлично",
    },
    EmojiEntry {
        glyph: "✌️",
        category: EmojiCategoryId::Gestures,
        keywords: "peace victory мир победа",
    },
    EmojiEntry {
        glyph: "🤞",
        category: EmojiCategoryId::Gestures,
        keywords: "crossed fingers luck удача",
    },
    EmojiEntry {
        glyph: "🤟",
        category: EmojiCategoryId::Gestures,
        keywords: "love rock коза",
    },
    EmojiEntry {
        glyph: "🤘",
        category: EmojiCategoryId::Gestures,
        keywords: "rock metal рок",
    },
    EmojiEntry {
        glyph: "👏",
        category: EmojiCategoryId::Gestures,
        keywords: "clap applause хлопки аплодисменты",
    },
    EmojiEntry {
        glyph: "🙌",
        category: EmojiCategoryId::Gestures,
        keywords: "hands celebrate ура руки вверх",
    },
    EmojiEntry {
        glyph: "🙏",
        category: EmojiCategoryId::Gestures,
        keywords: "pray please thanks спасибо прошу",
    },
    EmojiEntry {
        glyph: "🤝",
        category: EmojiCategoryId::Gestures,
        keywords: "handshake deal рукопожатие сделка",
    },
    EmojiEntry {
        glyph: "👋",
        category: EmojiCategoryId::Gestures,
        keywords: "wave hi bye привет пока",
    },
    EmojiEntry {
        glyph: "💪",
        category: EmojiCategoryId::Gestures,
        keywords: "muscle strong power сила мощь бицепс",
    },
    EmojiEntry {
        glyph: "🫂",
        category: EmojiCategoryId::Gestures,
        keywords: "hug объятия обнял",
    },
    EmojiEntry {
        glyph: "🤦",
        category: EmojiCategoryId::Gestures,
        keywords: "facepalm фейспалм стыд",
    },
    EmojiEntry {
        glyph: "🤷",
        category: EmojiCategoryId::Gestures,
        keywords: "shrug хз не знаю пожимаю плечами",
    },
    EmojiEntry {
        glyph: "👀",
        category: EmojiCategoryId::Gestures,
        keywords: "eyes look смотрю глаза слежу",
    },
    EmojiEntry {
        glyph: "🧠",
        category: EmojiCategoryId::Gestures,
        keywords: "brain smart мозг ум",
    },
    // Hearts & Effects
    EmojiEntry {
        glyph: "❤️",
        category: EmojiCategoryId::Hearts,
        keywords: "red heart love сердце любовь",
    },
    EmojiEntry {
        glyph: "🩷",
        category: EmojiCategoryId::Hearts,
        keywords: "pink heart розовое сердце",
    },
    EmojiEntry {
        glyph: "💜",
        category: EmojiCategoryId::Hearts,
        keywords: "purple heart фиолетовое сердце астра",
    },
    EmojiEntry {
        glyph: "💙",
        category: EmojiCategoryId::Hearts,
        keywords: "blue heart синее сердце",
    },
    EmojiEntry {
        glyph: "💚",
        category: EmojiCategoryId::Hearts,
        keywords: "green heart зеленое сердце",
    },
    EmojiEntry {
        glyph: "🖤",
        category: EmojiCategoryId::Hearts,
        keywords: "black heart черное сердце",
    },
    EmojiEntry {
        glyph: "🤍",
        category: EmojiCategoryId::Hearts,
        keywords: "white heart белое сердце",
    },
    EmojiEntry {
        glyph: "💔",
        category: EmojiCategoryId::Hearts,
        keywords: "broken heart разбитое сердце",
    },
    EmojiEntry {
        glyph: "💖",
        category: EmojiCategoryId::Hearts,
        keywords: "sparkling heart сияющее сердце",
    },
    EmojiEntry {
        glyph: "❤️‍🔥",
        category: EmojiCategoryId::Hearts,
        keywords: "heart fire горящее сердце страсть",
    },
    EmojiEntry {
        glyph: "🔥",
        category: EmojiCategoryId::Hearts,
        keywords: "fire lit hot огонь имба жара топ",
    },
    EmojiEntry {
        glyph: "⚡",
        category: EmojiCategoryId::Hearts,
        keywords: "lightning zap bolt молния астра энергия",
    },
    EmojiEntry {
        glyph: "✨",
        category: EmojiCategoryId::Hearts,
        keywords: "sparkles magic блеск магия красота",
    },
    EmojiEntry {
        glyph: "💥",
        category: EmojiCategoryId::Hearts,
        keywords: "boom explosion взрыв бах",
    },
    EmojiEntry {
        glyph: "💯",
        category: EmojiCategoryId::Hearts,
        keywords: "100 hundred сотка факт",
    },
    EmojiEntry {
        glyph: "⭐",
        category: EmojiCategoryId::Hearts,
        keywords: "star favorite звезда избранное",
    },
    EmojiEntry {
        glyph: "🌟",
        category: EmojiCategoryId::Hearts,
        keywords: "glowing star сияющая звезда",
    },
    EmojiEntry {
        glyph: "🌙",
        category: EmojiCategoryId::Hearts,
        keywords: "moon night луна ночь",
    },
    EmojiEntry {
        glyph: "❄️",
        category: EmojiCategoryId::Hearts,
        keywords: "snow ice cold снег лед мороз",
    },
    // Animals
    EmojiEntry {
        glyph: "🐱",
        category: EmojiCategoryId::Animals,
        keywords: "cat kitty кот кошка киса",
    },
    EmojiEntry {
        glyph: "🐶",
        category: EmojiCategoryId::Animals,
        keywords: "dog puppy собака пес щенок",
    },
    EmojiEntry {
        glyph: "🦊",
        category: EmojiCategoryId::Animals,
        keywords: "fox лиса лис",
    },
    EmojiEntry {
        glyph: "🐺",
        category: EmojiCategoryId::Animals,
        keywords: "wolf волк ауф",
    },
    EmojiEntry {
        glyph: "🐻",
        category: EmojiCategoryId::Animals,
        keywords: "bear медведь мишка",
    },
    EmojiEntry {
        glyph: "🐼",
        category: EmojiCategoryId::Animals,
        keywords: "panda панда",
    },
    EmojiEntry {
        glyph: "🐸",
        category: EmojiCategoryId::Animals,
        keywords: "frog pepe лягушка жаба пепе",
    },
    EmojiEntry {
        glyph: "🦁",
        category: EmojiCategoryId::Animals,
        keywords: "lion лев",
    },
    EmojiEntry {
        glyph: "🦉",
        category: EmojiCategoryId::Animals,
        keywords: "owl сова",
    },
    EmojiEntry {
        glyph: "🦅",
        category: EmojiCategoryId::Animals,
        keywords: "eagle орел",
    },
    EmojiEntry {
        glyph: "🦇",
        category: EmojiCategoryId::Animals,
        keywords: "bat летучая мышь ночь",
    },
    EmojiEntry {
        glyph: "🐉",
        category: EmojiCategoryId::Animals,
        keywords: "dragon дракон",
    },
    EmojiEntry {
        glyph: "🦈",
        category: EmojiCategoryId::Animals,
        keywords: "shark акула",
    },
    EmojiEntry {
        glyph: "🐝",
        category: EmojiCategoryId::Animals,
        keywords: "bee пчела",
    },
    EmojiEntry {
        glyph: "🦋",
        category: EmojiCategoryId::Animals,
        keywords: "butterfly бабочка",
    },
    EmojiEntry {
        glyph: "🐧",
        category: EmojiCategoryId::Animals,
        keywords: "penguin linux пингвин",
    },
    // Food & Drink
    EmojiEntry {
        glyph: "🍕",
        category: EmojiCategoryId::Food,
        keywords: "pizza пицца еда",
    },
    EmojiEntry {
        glyph: "🍔",
        category: EmojiCategoryId::Food,
        keywords: "burger бургер еда",
    },
    EmojiEntry {
        glyph: "🍟",
        category: EmojiCategoryId::Food,
        keywords: "fries картошка фри",
    },
    EmojiEntry {
        glyph: "🍣",
        category: EmojiCategoryId::Food,
        keywords: "sushi суши роллы",
    },
    EmojiEntry {
        glyph: "🍜",
        category: EmojiCategoryId::Food,
        keywords: "ramen noodles рамен дошик лапша",
    },
    EmojiEntry {
        glyph: "🌮",
        category: EmojiCategoryId::Food,
        keywords: "taco тако",
    },
    EmojiEntry {
        glyph: "🍩",
        category: EmojiCategoryId::Food,
        keywords: "donut пончик",
    },
    EmojiEntry {
        glyph: "🍰",
        category: EmojiCategoryId::Food,
        keywords: "cake торт десерт др",
    },
    EmojiEntry {
        glyph: "🍓",
        category: EmojiCategoryId::Food,
        keywords: "strawberry клубника ягода",
    },
    EmojiEntry {
        glyph: "🍒",
        category: EmojiCategoryId::Food,
        keywords: "cherries вишня",
    },
    EmojiEntry {
        glyph: "☕",
        category: EmojiCategoryId::Food,
        keywords: "coffee morning кофе утро чай",
    },
    EmojiEntry {
        glyph: "🍵",
        category: EmojiCategoryId::Food,
        keywords: "tea чай матча",
    },
    EmojiEntry {
        glyph: "🍺",
        category: EmojiCategoryId::Food,
        keywords: "beer пиво бар",
    },
    EmojiEntry {
        glyph: "🍷",
        category: EmojiCategoryId::Food,
        keywords: "wine вино бокал",
    },
    EmojiEntry {
        glyph: "🥃",
        category: EmojiCategoryId::Food,
        keywords: "whiskey виски",
    },
    EmojiEntry {
        glyph: "🍾",
        category: EmojiCategoryId::Food,
        keywords: "champagne шампанское праздник",
    },
    // Games & Activities
    EmojiEntry {
        glyph: "🎮",
        category: EmojiCategoryId::Games,
        keywords: "game controller геймпад игра катка",
    },
    EmojiEntry {
        glyph: "🕹️",
        category: EmojiCategoryId::Games,
        keywords: "joystick джойстик аркада",
    },
    EmojiEntry {
        glyph: "🎲",
        category: EmojiCategoryId::Games,
        keywords: "dice кубик кости рандом",
    },
    EmojiEntry {
        glyph: "🎯",
        category: EmojiCategoryId::Games,
        keywords: "target дартс цель",
    },
    EmojiEntry {
        glyph: "🏆",
        category: EmojiCategoryId::Games,
        keywords: "trophy win кубок победа гг",
    },
    EmojiEntry {
        glyph: "🥇",
        category: EmojiCategoryId::Games,
        keywords: "gold medal золото 1 место",
    },
    EmojiEntry {
        glyph: "🎧",
        category: EmojiCategoryId::Games,
        keywords: "headphones music наушники музыка звук",
    },
    EmojiEntry {
        glyph: "🎵",
        category: EmojiCategoryId::Games,
        keywords: "music note музыка нота",
    },
    EmojiEntry {
        glyph: "🎸",
        category: EmojiCategoryId::Games,
        keywords: "guitar гитара рок",
    },
    EmojiEntry {
        glyph: "🎬",
        category: EmojiCategoryId::Games,
        keywords: "movie cinema фильм кино",
    },
    EmojiEntry {
        glyph: "🚀",
        category: EmojiCategoryId::Games,
        keywords: "rocket launch ракета поехали старт",
    },
    EmojiEntry {
        glyph: "⚽",
        category: EmojiCategoryId::Games,
        keywords: "soccer football футбол мяч",
    },
    EmojiEntry {
        glyph: "🏀",
        category: EmojiCategoryId::Games,
        keywords: "basketball баскетбол",
    },
    EmojiEntry {
        glyph: "🥊",
        category: EmojiCategoryId::Games,
        keywords: "boxing fight бокс драка",
    },
    EmojiEntry {
        glyph: "👑",
        category: EmojiCategoryId::Games,
        keywords: "crown king корона король топ",
    },
    EmojiEntry {
        glyph: "💎",
        category: EmojiCategoryId::Games,
        keywords: "diamond gem алмаз кристалл",
    },
    // Objects & Tech
    EmojiEntry {
        glyph: "💻",
        category: EmojiCategoryId::Objects,
        keywords: "laptop code dev ноут код работа",
    },
    EmojiEntry {
        glyph: "🖥️",
        category: EmojiCategoryId::Objects,
        keywords: "desktop monitor экран пк монитор",
    },
    EmojiEntry {
        glyph: "📱",
        category: EmojiCategoryId::Objects,
        keywords: "phone mobile телефон смартфон",
    },
    EmojiEntry {
        glyph: "🎙️",
        category: EmojiCategoryId::Objects,
        keywords: "mic voice микрофон войс голос",
    },
    EmojiEntry {
        glyph: "🎥",
        category: EmojiCategoryId::Objects,
        keywords: "camera video камера видео кружок",
    },
    EmojiEntry {
        glyph: "🔒",
        category: EmojiCategoryId::Objects,
        keywords: "lock e2ee secret замок шифр секрет",
    },
    EmojiEntry {
        glyph: "🔑",
        category: EmojiCategoryId::Objects,
        keywords: "key ключ доступ",
    },
    EmojiEntry {
        glyph: "📡",
        category: EmojiCategoryId::Objects,
        keywords: "ping antenna связь пинг сеть",
    },
    EmojiEntry {
        glyph: "⚙️",
        category: EmojiCategoryId::Objects,
        keywords: "gear settings шестеренка настройки",
    },
    EmojiEntry {
        glyph: "🛠️",
        category: EmojiCategoryId::Objects,
        keywords: "tools fix инструменты починить",
    },
    EmojiEntry {
        glyph: "💡",
        category: EmojiCategoryId::Objects,
        keywords: "idea bulb идея лампочка предложка",
    },
    EmojiEntry {
        glyph: "🐛",
        category: EmojiCategoryId::Objects,
        keywords: "bug баг жук ошибка",
    },
    EmojiEntry {
        glyph: "🎉",
        category: EmojiCategoryId::Objects,
        keywords: "tada party confetti ура салют праздник",
    },
    EmojiEntry {
        glyph: "🎁",
        category: EmojiCategoryId::Objects,
        keywords: "gift present подарок",
    },
    EmojiEntry {
        glyph: "📌",
        category: EmojiCategoryId::Objects,
        keywords: "pin закреп пин",
    },
    EmojiEntry {
        glyph: "🔔",
        category: EmojiCategoryId::Objects,
        keywords: "bell alert уведомление колокол",
    },
    EmojiEntry {
        glyph: "✅",
        category: EmojiCategoryId::Objects,
        keywords: "check done yes готово ок да",
    },
    EmojiEntry {
        glyph: "❌",
        category: EmojiCategoryId::Objects,
        keywords: "cross no fail отмена нет ошибка",
    },
    EmojiEntry {
        glyph: "⚠️",
        category: EmojiCategoryId::Objects,
        keywords: "warn внимание тревога",
    },
    EmojiEntry {
        glyph: "💬",
        category: EmojiCategoryId::Objects,
        keywords: "chat speech чат сообщение",
    },
];

pub fn filter_emojis(query: &str, category: EmojiCategoryId) -> Vec<&'static EmojiEntry> {
    let q = query.trim().to_ascii_lowercase();
    let q_utf8 = query.trim().to_lowercase();
    if q.is_empty() && q_utf8.is_empty() {
        return EMOJI_CATALOG
            .iter()
            .filter(|e| e.category == category)
            .collect();
    }
    EMOJI_CATALOG
        .iter()
        .filter(|e| {
            e.glyph == query.trim()
                || e.keywords.contains(&q)
                || e.keywords.to_lowercase().contains(&q_utf8)
        })
        .collect()
}

#[cfg(test)]
pub fn canonicalize_gif_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed).trim();
    if let Some((path_part, query_part)) = no_frag.split_once('?') {
        let kept_params: Vec<(String, String)> = url::form_urlencoded::parse(query_part.as_bytes())
            .filter(|(k, _)| !k.eq_ignore_ascii_case("preview"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept_params.is_empty() {
            return path_part.to_string();
        }
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept_params {
            ser.append_pair(&k, &v);
        }
        return format!("{path_part}?{}", ser.finish());
    }
    no_frag.to_string()
}

pub fn make_safe_gif_filename(raw_id: &str) -> String {
    let trimmed = raw_id.trim();
    let without_ext =
        if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".gif") {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        };
    let clean: String = without_ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect();
    let stem = clean.strip_suffix("_gif").unwrap_or(&clean);
    if stem.is_empty() {
        "gif.gif".to_string()
    } else {
        format!("{stem}.gif")
    }
}

pub fn normalize_picker_frame_delay_ms(delay: Delay) -> u32 {
    let (num, den) = delay.numer_denom_ms();
    if num == 0 || den == 0 {
        return DEFAULT_PICKER_FRAME_DELAY_MS;
    }
    let ms = (u64::from(num) + u64::from(den) / 2) / u64::from(den);
    if ms < 10 {
        return DEFAULT_PICKER_FRAME_DELAY_MS;
    }
    (ms as u32).clamp(MIN_PICKER_FRAME_DELAY_MS, MAX_PICKER_FRAME_DELAY_MS)
}

fn picker_scaled_dims(src_w: u32, src_h: u32, max_dim: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_dim == 0 {
        return None;
    }
    if src_w <= max_dim && src_h <= max_dim {
        return Some((src_w, src_h));
    }
    let scale = max_dim as f64 / src_w.max(src_h) as f64;
    let dst_w = ((src_w as f64 * scale).round() as u32).clamp(1, max_dim);
    let dst_h = ((src_h as f64 * scale).round() as u32).clamp(1, max_dim);
    Some((dst_w, dst_h))
}

fn rgba_to_bgra_frame(mut buf: image::RgbaImage, delay_ms: u32) -> Frame {
    for pixel in buf.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Frame::from_parts(buf, 0, 0, Delay::from_numer_denom_ms(delay_ms, 1))
}

fn encode_animated_picker_frames<'a>(
    decoder: impl AnimationDecoder<'a>,
    src_w: u32,
    src_h: u32,
    max_dim: u32,
    max_frames: usize,
    max_decoded_bytes: usize,
) -> Option<Arc<RenderImage>> {
    let (dst_w, dst_h) = picker_scaled_dims(src_w, src_h, max_dim)?;
    let per_frame_bytes = (dst_w as usize)
        .saturating_mul(dst_h as usize)
        .saturating_mul(4)
        .max(1);
    let allowed_frames = (max_decoded_bytes / per_frame_bytes).clamp(1, max_frames.max(1));
    let source_cap = (allowed_frames.saturating_mul(4)).clamp(48, 240);

    let mut raw_frames: Vec<(image::RgbaImage, u32)> = Vec::new();
    for frame_res in decoder.into_frames() {
        if raw_frames.len() >= source_cap {
            break;
        }
        let Ok(frame) = frame_res else {
            continue;
        };
        let delay_ms = normalize_picker_frame_delay_ms(frame.delay());
        let rgba = frame.into_buffer();
        raw_frames.push((rgba, delay_ms));
    }
    if raw_frames.is_empty() {
        return None;
    }

    let need_resize = dst_w != src_w || dst_h != src_h;
    let total = raw_frames.len();
    let keep_count = total.min(allowed_frames);
    let mut out_frames: smallvec::SmallVec<[Frame; 1]> = smallvec::SmallVec::new();

    if keep_count == total {
        for (rgba, delay_ms) in raw_frames {
            let scaled = if need_resize {
                DynamicImage::ImageRgba8(rgba)
                    .resize_exact(dst_w, dst_h, FilterType::Triangle)
                    .into_rgba8()
            } else {
                rgba
            };
            out_frames.push(rgba_to_bgra_frame(scaled, delay_ms));
        }
    } else {
        for bucket in 0..keep_count {
            let start = bucket * total / keep_count;
            let end = ((bucket + 1) * total / keep_count)
                .max(start + 1)
                .min(total);
            let combined_delay: u32 = raw_frames[start..end]
                .iter()
                .map(|(_, d)| *d)
                .fold(0u32, |acc, d| acc.saturating_add(d))
                .clamp(MIN_PICKER_FRAME_DELAY_MS, MAX_PICKER_FRAME_DELAY_MS);
            let rgba = std::mem::replace(&mut raw_frames[start].0, image::RgbaImage::new(0, 0));
            let scaled = if need_resize {
                DynamicImage::ImageRgba8(rgba)
                    .resize_exact(dst_w, dst_h, FilterType::Triangle)
                    .into_rgba8()
            } else {
                rgba
            };
            out_frames.push(rgba_to_bgra_frame(scaled, combined_delay));
        }
    }

    if out_frames.is_empty() {
        None
    } else {
        Some(Arc::new(RenderImage::new(out_frames)))
    }
}

fn decode_static_picker_from_decoder(
    mut decoder: impl ImageDecoder,
    max_dim: u32,
) -> Option<Arc<RenderImage>> {
    let orientation = decoder.orientation().ok();
    let mut dyn_img = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orient) = orientation {
        dyn_img.apply_orientation(orient);
    }
    let (dst_w, dst_h) = picker_scaled_dims(dyn_img.width(), dyn_img.height(), max_dim)?;
    if dst_w != dyn_img.width() || dst_h != dyn_img.height() {
        dyn_img = dyn_img.resize(dst_w, dst_h, FilterType::Triangle);
    }
    let rgba = dyn_img.into_rgba8();
    Some(Arc::new(RenderImage::new(smallvec::smallvec![
        rgba_to_bgra_frame(rgba, DEFAULT_PICKER_FRAME_DELAY_MS)
    ])))
}

/// Decodes PNG/JPEG/WebP/GIF bytes into a VRAM-bounded `RenderImage` preserving animation delays.
pub fn decode_picker_render_image(
    bytes: &[u8],
    max_dim: u32,
    max_frames: usize,
    max_decoded_bytes: usize,
) -> Option<Arc<RenderImage>> {
    if bytes.is_empty() {
        return None;
    }
    let fmt = image::guess_format(bytes).ok()?;
    match fmt {
        image::ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
            let (src_w, src_h) = decoder.dimensions();
            encode_animated_picker_frames(
                decoder,
                src_w,
                src_h,
                max_dim,
                max_frames,
                max_decoded_bytes,
            )
        }
        image::ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(image::Rgba([0, 0, 0, 0]));
                let (src_w, src_h) = decoder.dimensions();
                encode_animated_picker_frames(
                    decoder,
                    src_w,
                    src_h,
                    max_dim,
                    max_frames,
                    max_decoded_bytes,
                )
            } else {
                decode_static_picker_from_decoder(decoder, max_dim)
            }
        }
        image::ImageFormat::Png | image::ImageFormat::Jpeg => {
            let mut dyn_img = image::load_from_memory_with_format(bytes, fmt).ok()?;
            let (dst_w, dst_h) = picker_scaled_dims(dyn_img.width(), dyn_img.height(), max_dim)?;
            if dst_w != dyn_img.width() || dst_h != dyn_img.height() {
                dyn_img = dyn_img.resize(dst_w, dst_h, FilterType::Triangle);
            }
            let rgba = dyn_img.into_rgba8();
            Some(Arc::new(RenderImage::new(smallvec::smallvec![
                rgba_to_bgra_frame(rgba, DEFAULT_PICKER_FRAME_DELAY_MS)
            ])))
        }
        _ => None,
    }
}

pub struct MediaPickerState {
    pub open: bool,
    pub tab: MediaPickerTab,
    pub active_emoji_category: EmojiCategoryId,
    pub search_focused: bool,
    pub emoji_query: String,
    pub recent_emojis: Vec<String>,
    pub sticker_packs: Vec<StickerPack>,
    pub active_pack_id: String,
    pub stickers_loading: bool,
    pub stickers_error: Option<String>,
    pub stickers_loaded_once: bool,
    pub custom_emojis: Vec<CustomEmojiItem>,
    pub gif_subtab: GifPickerSubTab,
    pub favorite_gifs: Vec<GifItem>,
    pub favorites_loaded_once: bool,
    pub favorites_loading: bool,
    pub trending_gifs: Vec<GifItem>,
    pub gif_results: Vec<GifItem>,
    pub gif_query: String,
    pub gifs_loading: bool,
    pub gifs_error: Option<String>,
    pub gif_search_seq: u64,
    pub gif_search_abort: Option<tokio::task::AbortHandle>,
    pub preview_cache: HashMap<String, Arc<RenderImage>>,
    pub preview_order: VecDeque<String>,
    pub preview_loading: HashSet<String>,
    pub preview_failed: HashSet<String>,
    pub preview_aborts: HashMap<String, tokio::task::AbortHandle>,
    pub sending_media: bool,
    pub anchor_btn_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
}

impl Default for MediaPickerState {
    fn default() -> Self {
        Self {
            open: false,
            tab: MediaPickerTab::Emoji,
            active_emoji_category: EmojiCategoryId::Smileys,
            search_focused: false,
            emoji_query: String::new(),
            recent_emojis: Vec::new(),
            sticker_packs: Vec::new(),
            active_pack_id: String::new(),
            stickers_loading: false,
            stickers_error: None,
            stickers_loaded_once: false,
            custom_emojis: Vec::new(),
            gif_subtab: GifPickerSubTab::Trending,
            favorite_gifs: Vec::new(),
            favorites_loaded_once: false,
            favorites_loading: false,
            trending_gifs: Vec::new(),
            gif_results: Vec::new(),
            gif_query: String::new(),
            gifs_loading: false,
            gifs_error: None,
            gif_search_seq: 0,
            gif_search_abort: None,
            preview_cache: HashMap::new(),
            preview_order: VecDeque::new(),
            preview_loading: HashSet::new(),
            preview_failed: HashSet::new(),
            preview_aborts: HashMap::new(),
            sending_media: false,
            anchor_btn_bounds: Rc::new(RefCell::new(None)),
        }
    }
}

impl MediaPickerState {
    pub fn record_recent(&mut self, emoji: &str) {
        record_recent_emoji(&mut self.recent_emojis, emoji);
    }

    pub fn active_sticker_pack(&self) -> Option<&StickerPack> {
        self.sticker_packs
            .iter()
            .find(|p| p.id == self.active_pack_id)
            .or_else(|| self.sticker_packs.first())
    }

    pub fn is_showing_favorites(&self) -> bool {
        self.gif_query.trim().is_empty() && self.gif_subtab == GifPickerSubTab::Favorites
    }

    pub fn visible_gifs(&self) -> &[GifItem] {
        if self.gif_query.trim().is_empty() {
            match self.gif_subtab {
                GifPickerSubTab::Favorites => &self.favorite_gifs,
                GifPickerSubTab::Trending => &self.trending_gifs,
            }
        } else {
            &self.gif_results
        }
    }

    pub fn is_favorited(&self, raw_url: &str) -> bool {
        let key = normalize_gif_favorite_key(raw_url);
        !key.is_empty() && self.favorite_gifs.iter().any(|g| g.favorite_key() == key)
    }

    pub fn find_favorite(&self, raw_url: &str) -> Option<&GifItem> {
        let key = normalize_gif_favorite_key(raw_url);
        if key.is_empty() {
            return None;
        }
        self.favorite_gifs.iter().find(|g| g.favorite_key() == key)
    }

    pub fn set_favorite_gifs(&mut self, items: Vec<GifItem>) {
        self.favorite_gifs = normalize_and_dedup_favorite_gifs(items);
    }

    pub fn abort_gif_search(&mut self) {
        if let Some(handle) = self.gif_search_abort.take() {
            handle.abort();
        }
    }

    pub fn cancel_stale_previews(&mut self, active_keys: &HashSet<String>) {
        let stale: Vec<String> = self
            .preview_aborts
            .keys()
            .filter(|k| !active_keys.contains(*k))
            .cloned()
            .collect();
        for key in stale {
            if let Some(handle) = self.preview_aborts.remove(&key) {
                handle.abort();
            }
            self.preview_loading.remove(&key);
        }
    }

    pub fn insert_preview(&mut self, key: String, image: Arc<RenderImage>, cx: &mut App) {
        self.preview_aborts.remove(&key);
        self.preview_loading.remove(&key);
        self.preview_failed.remove(&key);
        self.preview_order.retain(|k| k != &key);
        self.preview_order.push_back(key.clone());
        if let Some(old) = self.preview_cache.insert(key, image) {
            cx.drop_image(old, None);
        }
        while self.preview_cache.len() > MAX_PICKER_RENDER_IMAGES {
            let Some(oldest) = self.preview_order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.preview_cache.remove(&oldest) {
                cx.drop_image(evicted, None);
            }
        }
    }

    pub fn drop_all_previews(&mut self, cx: &mut App) {
        self.abort_gif_search();
        for (_, handle) in self.preview_aborts.drain() {
            handle.abort();
        }
        self.preview_order.clear();
        self.preview_loading.clear();
        self.preview_failed.clear();
        for (_, img) in self.preview_cache.drain() {
            cx.drop_image(img, None);
        }
    }
}

pub fn build_smiley_icon_paths(origin_x: f32, origin_y: f32, size_px: f32) -> Vec<gpui::Path> {
    let scale = size_px / 24.0;
    let pt = |vx: f32, vy: f32| point(px(origin_x + vx * scale), px(origin_y + vy * scale));
    let stroke_width = 1.55;
    let make_pb = |w: f32| {
        PathBuilder::stroke(px(w)).with_style(PathStyle::Stroke(StrokeOptions {
            line_width: w,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        }))
    };

    // Smooth 8-segment quadratic Bezier approximation of circle (cx=12, cy=12, r=8.75)
    let mut ring = make_pb(stroke_width);
    let r = 8.75_f32;
    let r_ctrl = r / (std::f32::consts::FRAC_PI_8).cos();
    let p_at = |rad: f32, rad_len: f32| pt(12.0 + rad_len * rad.cos(), 12.0 + rad_len * rad.sin());
    ring.move_to(p_at(0.0, r));
    for step in 0..8 {
        let a_mid = (step as f32 + 0.5) * std::f32::consts::FRAC_PI_4;
        let a_end = (step as f32 + 1.0) * std::f32::consts::FRAC_PI_4;
        ring.curve_to(p_at(a_end, r), p_at(a_mid, r_ctrl));
    }

    let mut left_eye = make_pb(2.05);
    left_eye.move_to(pt(9.1, 9.6));
    left_eye.line_to(pt(9.1, 9.8));

    let mut right_eye = make_pb(2.05);
    right_eye.move_to(pt(14.9, 9.6));
    right_eye.line_to(pt(14.9, 9.8));

    let mut smile = make_pb(stroke_width);
    smile.move_to(pt(8.4, 14.1));
    smile.curve_to(pt(15.6, 14.1), pt(12.0, 17.6));

    [ring, left_eye, right_eye, smile]
        .into_iter()
        .filter_map(|pb| pb.build().ok())
        .collect()
}

pub fn render_media_picker_trigger_icon(active: bool) -> gpui::Canvas<()> {
    let color = if active {
        rgba(0xffffffff)
    } else {
        rgba(0xcbd5e1ee)
    };
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let draw_size = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            let ox = f32::from(bounds.left()) + (f32::from(bounds.size.width) - draw_size) * 0.5;
            let oy = f32::from(bounds.top()) + (f32::from(bounds.size.height) - draw_size) * 0.5;
            for path in build_smiley_icon_paths(ox, oy, draw_size) {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(16.0))
    .flex_shrink_0()
}

pub fn picker_sticker_cache_key(stk: &StickerItem) -> String {
    format!("stk:{}", stk.url.trim())
}

pub fn picker_gif_cache_key(gif: &GifItem) -> String {
    let target = ensure_gif_preview_url(&gif.url, gif.preview_url.as_deref());
    let key_src = if target.is_empty() {
        canonicalize_gif_full_url(&gif.url)
    } else {
        target
    };
    format!("gif:{key_src}")
}

pub fn picker_custom_emoji_cache_key(ce: &CustomEmojiItem) -> String {
    format!("ce:{}", ce.url.trim())
}

fn render_segmented_tab_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    target_tab: MediaPickerTab,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_1()
        .h(px(30.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .bg(if active {
            AstraTheme::accent_primary()
        } else {
            rgba(0x00000000)
        })
        .hover(|s| {
            s.bg(if active {
                AstraTheme::accent_primary_hover()
            } else {
                AstraTheme::pill_hover()
            })
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::BOLD)
        .text_color(if active {
            AstraTheme::text_primary()
        } else {
            AstraTheme::text_secondary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.switch_media_picker_tab(target_tab, cx);
        }))
        .child(label)
}

fn render_search_box(
    id: &'static str,
    clear_id: &'static str,
    query: &str,
    placeholder: &'static str,
    focused: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let is_empty = query.is_empty();
    let display_str = if is_empty {
        placeholder.to_string()
    } else if focused {
        format!("{query}│")
    } else {
        query.to_string()
    };

    div()
        .id(id)
        .flex_shrink_0()
        .h(px(36.0))
        .px_3()
        .rounded(px(12.0))
        .cursor_text()
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(if focused {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .items_center()
        .gap_2()
        .on_click(cx.listener(|this, _, _, cx| {
            if let AppScreen::Workspace(ref mut w) = this.screen {
                w.composer.blur();
                w.media_picker.search_focused = true;
                cx.notify();
            }
        }))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(AstraTheme::text_muted())
                .child("🔎"),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .text_xs()
                .text_color(if is_empty {
                    AstraTheme::text_muted()
                } else {
                    AstraTheme::text_primary()
                })
                .child(display_str),
        )
        .when(!is_empty, |row| {
            row.child(
                div()
                    .id(clear_id)
                    .size(px(20.0))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.5))
                    .text_color(AstraTheme::text_secondary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_media_picker_search(cx);
                    }))
                    .child("✕"),
            )
        })
}

pub fn render_media_picker_popover(
    ws: &LiveWorkspaceState,
    viewport_width: Pixels,
    viewport_height: Pixels,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let mp = &ws.media_picker;
    let vp_w = f32::from(viewport_width).max(360.0);
    let vp_h = f32::from(viewport_height).max(340.0);
    let width_px = 428.0_f32.min((vp_w - 24.0).max(300.0));
    let anchor = *mp.anchor_btn_bounds.borrow();
    let bottom_px = anchor
        .map(|b| (f32::from(viewport_height - b.top()) + 10.0).max(68.0))
        .unwrap_or(72.0);
    let desired_left = anchor
        .map(|b| f32::from(b.right()) - width_px)
        .unwrap_or(vp_w - width_px - 260.0);
    let max_left = (vp_w - width_px - 12.0).max(12.0);
    let left_px = desired_left.clamp(12.0, max_left);
    let height_px = (vp_h - bottom_px - 16.0).clamp(260.0, 456.0);

    let active_tab = mp.tab;
    let has_server_emojis = !mp.custom_emojis.is_empty();

    let mut body = div()
        .id("composer-media-picker-popover")
        .absolute()
        .bottom(px(bottom_px))
        .left(px(left_px))
        .occlude()
        .w(px(width_px))
        .h(px(height_px))
        .p(px(12.0))
        .rounded(px(22.0))
        .border_1()
        .border_color(rgba(0xffffff26))
        .shadow(AstraTheme::center_island_shadows())
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(cx.listener(|this, ev, _window, cx| {
            this.handle_glass_cursor_move(ev, cx);
        }))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(AstraTheme::glass_backdrop_layer(
            gpui::Corners::all(px(22.0)),
            AstraTheme::picker_glass_params(),
        ))
        // Header segmented bar + close button
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .p(px(4.0))
                        .rounded(px(13.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(render_segmented_tab_btn(
                            "picker-tab-emoji",
                            "😀 Эмодзи",
                            active_tab == MediaPickerTab::Emoji,
                            MediaPickerTab::Emoji,
                            cx,
                        ))
                        .child(render_segmented_tab_btn(
                            "picker-tab-stickers",
                            "✨ Стикеры",
                            active_tab == MediaPickerTab::Stickers,
                            MediaPickerTab::Stickers,
                            cx,
                        ))
                        .child(render_segmented_tab_btn(
                            "picker-tab-gif",
                            "🎬 GIF",
                            active_tab == MediaPickerTab::Gif,
                            MediaPickerTab::Gif,
                            cx,
                        )),
                )
                .child(
                    div()
                        .id("picker-close-btn")
                        .size(px(30.0))
                        .flex_shrink_0()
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
                            this.close_media_picker(cx);
                        }))
                        .child("✕"),
                ),
        );

    match active_tab {
        MediaPickerTab::Emoji => {
            body = body.child(render_emoji_tab(mp, has_server_emojis, cx));
        }
        MediaPickerTab::Stickers => {
            body = body.child(render_stickers_tab(mp, cx));
        }
        MediaPickerTab::Gif => {
            body = body.child(render_gif_tab(mp, cx));
        }
    }

    body.into_any_element()
}

fn render_emoji_tab(
    mp: &MediaPickerState,
    has_server_emojis: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let query_empty = mp.emoji_query.trim().is_empty();
    let active_cat = mp.active_emoji_category;

    let mut tab_col = div()
        .min_h_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(render_search_box(
            "picker-emoji-search",
            "picker-emoji-clear",
            &mp.emoji_query,
            "Поиск эмодзи (улыбка, огонь, cat)...",
            mp.search_focused,
            cx,
        ));

    // Category pill strip
    let mut cat_strip = div().flex_shrink_0().flex().flex_wrap().gap(px(5.0));
    for &cat in EmojiCategoryId::standard_categories() {
        let is_active = active_cat == cat && query_empty;
        cat_strip = cat_strip.child(
            div()
                .id(SharedString::from(format!("emoji-cat-{cat:?}")))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .bg(if is_active {
                    AstraTheme::active_channel_bg()
                } else {
                    AstraTheme::pill_idle()
                })
                .border_1()
                .border_color(if is_active {
                    AstraTheme::accent_primary()
                } else {
                    AstraTheme::divider()
                })
                .hover(|s| s.bg(AstraTheme::pill_hover()))
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.media_picker.active_emoji_category = cat;
                        w.media_picker.emoji_query.clear();
                        w.media_picker.search_focused = false;
                        cx.notify();
                    }
                }))
                .child(cat.icon())
                .child(div().text_size(px(10.0)).child(cat.label())),
        );
    }
    if has_server_emojis {
        let is_srv = active_cat == EmojiCategoryId::Server && query_empty;
        cat_strip = cat_strip.child(
            div()
                .id("emoji-cat-Server")
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .bg(if is_srv {
                    AstraTheme::active_channel_bg()
                } else {
                    AstraTheme::pill_idle()
                })
                .border_1()
                .border_color(if is_srv {
                    AstraTheme::accent_primary()
                } else {
                    AstraTheme::divider()
                })
                .hover(|s| s.bg(AstraTheme::pill_hover()))
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.media_picker.active_emoji_category = EmojiCategoryId::Server;
                        w.media_picker.emoji_query.clear();
                        w.media_picker.search_focused = false;
                        cx.notify();
                    }
                    this.schedule_media_picker_previews(cx);
                }))
                .child(EmojiCategoryId::Server.icon())
                .child(
                    div()
                        .text_size(px(10.0))
                        .child(EmojiCategoryId::Server.label()),
                ),
        );
    }
    tab_col = tab_col.child(cat_strip);

    let mut scroll = div()
        .id("picker-emoji-scroll")
        .min_h_0()
        .flex_1()
        .overflow_y_scroll()
        .pr(px(2.0))
        .flex()
        .flex_col()
        .gap(px(10.0));

    if query_empty && !mp.recent_emojis.is_empty() && active_cat != EmojiCategoryId::Server {
        let mut rec_grid = div().grid().grid_cols(8).gap(px(4.0));
        for (idx, glyph) in mp.recent_emojis.iter().take(16).enumerate() {
            let g_owned = glyph.clone();
            rec_grid = rec_grid.child(
                div()
                    .id(SharedString::from(format!("emoji-recent-{idx}")))
                    .h(px(36.0))
                    .rounded(px(9.0))
                    .cursor_pointer()
                    .bg(rgba(0xffffff08))
                    .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(18.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.insert_emoji_into_composer(&g_owned, cx);
                    }))
                    .child(glyph.clone()),
            );
        }
        scroll = scroll.child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_muted())
                        .child("НЕДАВНИЕ"),
                )
                .child(rec_grid),
        );
    }

    if active_cat == EmojiCategoryId::Server && query_empty {
        let mut srv_grid = div().grid().grid_cols(5).gap(px(6.0));
        for (idx, ce) in mp.custom_emojis.iter().enumerate() {
            let ce_name = ce.name.clone();
            let cache_key = picker_custom_emoji_cache_key(ce);
            let cached = mp.preview_cache.get(&cache_key).cloned();
            let short_label = format!(":{}:", ce.name);
            let thumb: gpui::AnyElement = if let Some(render_img) = cached {
                let img_id = SharedString::from(format!("picker-ce-{idx}-{}", render_img.id.0));
                img(ImageSource::Render(render_img))
                    .id(img_id)
                    .size(px(28.0))
                    .object_fit(ObjectFit::Contain)
                    .into_any_element()
            } else {
                div().text_size(px(16.0)).child("⚡").into_any_element()
            };
            srv_grid = srv_grid.child(
                div()
                    .id(SharedString::from(format!("picker-ce-btn-{idx}")))
                    .p(px(6.0))
                    .rounded(px(11.0))
                    .cursor_pointer()
                    .bg(rgba(0xffffff0a))
                    .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(3.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.insert_custom_emoji_shortcode(&ce_name, cx);
                    }))
                    .child(thumb)
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(9.0))
                            .text_color(AstraTheme::text_muted())
                            .child(short_label),
                    ),
            );
        }
        scroll = scroll.child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_muted())
                        .child("ЭМОДЗИ СЕРВЕРА (:shortcode:)"),
                )
                .child(srv_grid),
        );
    } else {
        let entries = filter_emojis(&mp.emoji_query, active_cat);
        if entries.is_empty() {
            scroll = scroll.child(
                div()
                    .py_8()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child("Эмодзи по запросу не найдены"),
            );
        } else {
            let section_title = if query_empty {
                active_cat.label().to_uppercase()
            } else {
                format!("НАЙДЕНО ({})", entries.len())
            };
            let mut grid = div().grid().grid_cols(8).gap(px(4.0));
            for (idx, entry) in entries.into_iter().enumerate() {
                let g = entry.glyph;
                grid = grid.child(
                    div()
                        .id(SharedString::from(format!("emoji-cell-{idx}")))
                        .h(px(36.0))
                        .rounded(px(9.0))
                        .cursor_pointer()
                        .bg(rgba(0xffffff06))
                        .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(18.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.insert_emoji_into_composer(g, cx);
                        }))
                        .child(g),
                );
            }
            scroll = scroll.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_muted())
                            .child(section_title),
                    )
                    .child(grid),
            );
        }
    }

    tab_col.child(scroll)
}

fn render_stickers_tab(mp: &MediaPickerState, cx: &mut Context<AstraWorkspaceView>) -> gpui::Div {
    let active_pack = mp.active_sticker_pack();
    let active_pack_id = active_pack.map(|p| p.id.as_str()).unwrap_or("");
    let sending_now = mp.sending_media;

    let mut header = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap_2();
    let mut pack_pills = div().min_w_0().flex_1().flex().flex_wrap().gap(px(5.0));
    for (idx, pack) in mp.sticker_packs.iter().enumerate() {
        let is_active = pack.id == active_pack_id;
        let p_id = pack.id.clone();
        let label = if pack.icon.trim().is_empty() {
            pack.name.clone()
        } else {
            format!("{} {}", pack.icon.trim(), pack.name.trim())
        };
        pack_pills = pack_pills.child(
            div()
                .id(SharedString::from(format!("sticker-pack-pill-{idx}")))
                .px(px(9.0))
                .py(px(4.0))
                .rounded_full()
                .cursor_pointer()
                .bg(if is_active {
                    AstraTheme::active_channel_bg()
                } else {
                    AstraTheme::pill_idle()
                })
                .border_1()
                .border_color(if is_active {
                    AstraTheme::accent_primary()
                } else {
                    AstraTheme::divider()
                })
                .hover(|s| s.bg(AstraTheme::pill_hover()))
                .text_size(px(11.0))
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_sticker_pack(p_id.clone(), cx);
                }))
                .child(label),
        );
    }
    header = header.child(pack_pills).child(
        div()
            .id("picker-stickers-refresh")
            .size(px(26.0))
            .flex_shrink_0()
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
                this.refresh_picker_stickers(cx);
            }))
            .child("↻"),
    );

    let mut content = div()
        .id("picker-stickers-scroll")
        .min_h_0()
        .flex_1()
        .overflow_y_scroll()
        .pr(px(2.0));

    if mp.stickers_loading && mp.sticker_packs.is_empty() {
        content = content.child(
            div()
                .py_12()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .child("⏳ Загрузка стикерпаков..."),
        );
    } else if let Some(ref err) = mp.stickers_error
        && mp.sticker_packs.is_empty()
    {
        content = content.child(
            div()
                .py_8()
                .px_4()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::danger_text())
                        .child(format!("⚠️ {err}")),
                )
                .child(
                    div()
                        .id("picker-stickers-retry")
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_picker_stickers(cx);
                        }))
                        .child("🔄 Повторить"),
                ),
        );
    } else {
        let stickers: Vec<StickerItem> =
            active_pack.map(|p| p.stickers.clone()).unwrap_or_default();
        if stickers.is_empty() {
            content = content.child(
                div()
                    .py_12()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child("В этом наборе пока нет стикеров"),
            );
        } else {
            let mut grid = div().grid().grid_cols(4).gap(px(8.0));
            for (idx, stk) in stickers.into_iter().enumerate() {
                let cache_key = picker_sticker_cache_key(&stk);
                let cached = mp.preview_cache.get(&cache_key).cloned();
                let is_loading = mp.preview_loading.contains(&cache_key);
                let stk_send = stk.clone();
                let fallback_icon = if stk.emoji.trim().is_empty() {
                    "✨".to_string()
                } else {
                    stk.emoji.clone()
                };
                let title = if stk.title.trim().is_empty() {
                    "Стикер".to_string()
                } else {
                    stk.title.clone()
                };

                let thumb: gpui::AnyElement = if let Some(render_img) = cached {
                    let img_id =
                        SharedString::from(format!("picker-stk-img-{idx}-{}", render_img.id.0));
                    img(ImageSource::Render(render_img))
                        .id(img_id)
                        .size(px(58.0))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    div()
                        .size(px(58.0))
                        .rounded(px(10.0))
                        .bg(rgba(0xffffff08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(22.0))
                        .child(if is_loading {
                            "⏳".to_string()
                        } else {
                            fallback_icon
                        })
                        .into_any_element()
                };

                grid = grid.child(
                    div()
                        .id(SharedString::from(format!("picker-stk-card-{idx}")))
                        .p(px(6.0))
                        .rounded(px(13.0))
                        .cursor_pointer()
                        .bg(rgba(0xffffff08))
                        .border_1()
                        .border_color(rgba(0xffffff12))
                        .hover(|s| {
                            s.bg(AstraTheme::active_channel_bg())
                                .border_color(AstraTheme::accent_primary())
                        })
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(4.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !sending_now {
                                this.send_picker_sticker(stk_send.clone(), cx);
                            }
                        }))
                        .child(thumb)
                        .child(
                            div()
                                .w_full()
                                .truncate()
                                .text_size(px(9.5))
                                .text_color(AstraTheme::text_secondary())
                                .child(title),
                        ),
                );
            }
            content = content.child(grid);
        }
    }

    div()
        .min_h_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(header)
        .child(content)
}

fn render_gif_subtab_pill(
    id: &'static str,
    label: SharedString,
    active: bool,
    target: GifPickerSubTab,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_1()
        .h(px(28.0))
        .rounded(px(9.0))
        .cursor_pointer()
        .bg(if active {
            AstraTheme::active_channel_bg()
        } else {
            rgba(0x00000000)
        })
        .border_1()
        .border_color(if active {
            AstraTheme::accent_primary()
        } else {
            rgba(0x00000000)
        })
        .hover(|s| {
            s.bg(if active {
                AstraTheme::active_channel_bg()
            } else {
                AstraTheme::pill_hover()
            })
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if active {
            AstraTheme::text_primary()
        } else {
            AstraTheme::text_secondary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.switch_gif_picker_subtab(target, cx);
        }))
        .child(label)
}

fn render_gif_tab(mp: &MediaPickerState, cx: &mut Context<AstraWorkspaceView>) -> gpui::Div {
    let sending_now = mp.sending_media;
    let query_empty = mp.gif_query.trim().is_empty();
    let showing_favorites = mp.is_showing_favorites();
    let visible = mp.visible_gifs();
    let cur_query = mp.gif_query.clone();
    let fav_count = mp.favorite_gifs.len();
    let fav_label: SharedString = if fav_count > 0 {
        format!("⭐ Избранное · {fav_count}").into()
    } else {
        "⭐ Избранное".into()
    };

    let subtab_bar = div()
        .flex_shrink_0()
        .p(px(3.0))
        .rounded(px(12.0))
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(AstraTheme::divider())
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(render_gif_subtab_pill(
            "picker-gif-subtab-trending",
            "🔥 Тренды".into(),
            query_empty && mp.gif_subtab == GifPickerSubTab::Trending,
            GifPickerSubTab::Trending,
            cx,
        ))
        .child(render_gif_subtab_pill(
            "picker-gif-subtab-favorites",
            fav_label,
            showing_favorites,
            GifPickerSubTab::Favorites,
            cx,
        ));

    let mut content = div()
        .id("picker-gif-scroll")
        .min_h_0()
        .flex_1()
        .overflow_y_scroll()
        .pr(px(2.0));

    let is_loading_active_view = if showing_favorites {
        mp.favorites_loading && visible.is_empty()
    } else {
        mp.gifs_loading && visible.is_empty()
    };

    if is_loading_active_view {
        content = content.child(
            div()
                .py_12()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .child("⏳ Загрузка GIF..."),
        );
    } else if !showing_favorites && mp.gifs_error.is_some() && visible.is_empty() {
        let err = mp.gifs_error.clone().unwrap_or_default();
        content = content.child(
            div()
                .py_8()
                .px_4()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::danger_text())
                        .child(format!("⚠️ {err}")),
                )
                .child(
                    div()
                        .id("picker-gif-retry")
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_gif_search(cur_query.clone(), true, cx);
                        }))
                        .child("🔄 Повторить"),
                ),
        );
    } else if visible.is_empty() {
        let empty_msg = if showing_favorites {
            "⭐ Избранных GIF пока нет — наведите на GIF в пикере или нажмите ПКМ по GIF в чате"
        } else {
            "GIF не найдены"
        };
        content = content.child(
            div()
                .py_12()
                .px_4()
                .flex()
                .items_center()
                .justify_center()
                .text_center()
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .child(empty_msg),
        );
    } else {
        let mut grid = div().grid().grid_cols(2).gap(px(8.0));
        for (idx, gif) in visible.iter().cloned().enumerate() {
            let cache_key = picker_gif_cache_key(&gif);
            let cached = mp.preview_cache.get(&cache_key).cloned();
            let is_loading = mp.preview_loading.contains(&cache_key);
            let is_failed = mp.preview_failed.contains(&cache_key);
            let is_fav = mp.is_favorited(&gif.url);
            let gif_send = gif.clone();
            let gif_fav = gif.clone();
            let card_group = SharedString::from(format!("picker-gif-grp-{idx}"));

            let inner: gpui::AnyElement = if let Some(render_img) = cached {
                let img_id =
                    SharedString::from(format!("picker-gif-img-{idx}-{}", render_img.id.0));
                img(ImageSource::Render(render_img))
                    .id(img_id)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element()
            } else {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(AstraTheme::text_muted())
                    .child(if is_loading {
                        "⏳ Загрузка..."
                    } else if is_failed {
                        "⚠️ GIF"
                    } else {
                        "🎬 GIF"
                    })
                    .into_any_element()
            };

            let star_btn = div()
                .id(SharedString::from(format!("picker-gif-fav-{idx}")))
                .absolute()
                .top(px(6.0))
                .right(px(6.0))
                .size(px(26.0))
                .rounded_full()
                .cursor_pointer()
                .bg(rgba(0x0b0816cc))
                .border_1()
                .border_color(if is_fav {
                    rgba(0xfbbf2488)
                } else {
                    rgba(0xffffff2e)
                })
                .hover(|s| {
                    s.bg(rgba(0x16112ae6)).border_color(if is_fav {
                        rgba(0xfbbf24dd)
                    } else {
                        AstraTheme::accent_primary()
                    })
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(if is_fav {
                    rgba(0xfbbf24ff)
                } else {
                    rgba(0xf8fafcee)
                })
                .opacity(0.0)
                .group_hover(card_group.clone(), |s| s.opacity(1.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_favorite_gif(gif_fav.clone(), false, cx);
                }))
                .child(if is_fav { "★" } else { "☆" });

            grid = grid.child(
                div()
                    .id(SharedString::from(format!("picker-gif-card-{idx}")))
                    .relative()
                    .group(card_group)
                    .h(px(116.0))
                    .rounded(px(13.0))
                    .overflow_hidden()
                    .cursor_pointer()
                    .bg(rgba(0x0b0816e6))
                    .border_1()
                    .border_color(rgba(0xffffff18))
                    .hover(|s| s.border_color(AstraTheme::accent_primary()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !sending_now {
                            this.send_picker_gif(gif_send.clone(), cx);
                        }
                    }))
                    .child(inner)
                    .child(star_btn),
            );
        }
        content = content.child(grid);
    }

    div()
        .min_h_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(render_search_box(
            "picker-gif-search",
            "picker-gif-clear",
            &mp.gif_query,
            "Поиск GIF без VPN...",
            mp.search_focused,
            cx,
        ))
        .child(subtab_bar)
        .child(content)
}

pub fn render_chat_gif_context_menu(
    menu: &ChatGifContextMenuState,
    is_favorited: bool,
    viewport_width: Pixels,
    viewport_height: Pixels,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let vp_w = f32::from(viewport_width).max(320.0);
    let vp_h = f32::from(viewport_height).max(240.0);
    let menu_w = 236.0_f32;
    let menu_h = 46.0_f32;
    let raw_x = f32::from(menu.anchor_pos.x);
    let raw_y = f32::from(menu.anchor_pos.y);
    let left_px = raw_x.clamp(12.0, (vp_w - menu_w - 12.0).max(12.0));
    let top_px = raw_y.clamp(12.0, (vp_h - menu_h - 12.0).max(12.0));

    let gif_target = menu.gif.clone();
    let (icon, label, icon_color) = if is_favorited {
        ("★", "Удалить из избранного", rgba(0xfbbf24ff))
    } else {
        (
            "☆",
            "Добавить в избранное",
            AstraTheme::accent_primary_light(),
        )
    };

    div()
        .id("chat-gif-context-menu-root")
        .absolute()
        .inset_0()
        .child(
            div()
                .id("chat-gif-context-menu-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_chat_gif_context_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_chat_gif_context_menu(cx);
                    }),
                ),
        )
        .child(
            div()
                .id("chat-gif-context-menu-card")
                .absolute()
                .left(px(left_px))
                .top(px(top_px))
                .w(px(menu_w))
                .p(px(5.0))
                .rounded(px(14.0))
                .occlude()
                .overflow_hidden()
                .border_1()
                .border_color(rgba(0xffffff28))
                .shadow(AstraTheme::center_island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(14.0)),
                    AstraTheme::picker_glass_params(),
                ))
                .child(
                    div()
                        .id("chat-gif-context-menu-fav-action")
                        .w_full()
                        .h(px(34.0))
                        .px_3()
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_chat_gif_context_menu(cx);
                            this.toggle_favorite_gif(gif_target.clone(), true, cx);
                        }))
                        .child(div().text_size(px(14.0)).text_color(icon_color).child(icon))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(label),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn emoji_filter_matches_russian_english_and_category() {
        let cat_hits = filter_emojis("кот", EmojiCategoryId::Smileys);
        assert!(cat_hits.iter().any(|e| e.glyph == "🐱"));

        let cat_en_hits = filter_emojis("FIRE", EmojiCategoryId::Smileys);
        assert!(cat_en_hits.iter().any(|e| e.glyph == "🔥"));

        let games_only = filter_emojis("", EmojiCategoryId::Games);
        assert!(!games_only.is_empty());
        assert!(
            games_only
                .iter()
                .all(|e| e.category == EmojiCategoryId::Games)
        );
    }

    #[test]
    fn safe_gif_filename_and_canonical_url_behave_cleanly() {
        assert_eq!(
            make_safe_gif_filename("FtNmILM2m2QAAAAM"),
            "FtNmILM2m2QAAAAM.gif"
        );
        assert_eq!(make_safe_gif_filename("foo.gif"), "foo.gif");
        assert_eq!(make_safe_gif_filename("bad/../../id_gif"), "badid.gif");
        assert_eq!(make_safe_gif_filename(""), "gif.gif");

        assert_eq!(
            canonicalize_gif_url("/uploads/gifcache/abc__cat.gif?preview=1#frag"),
            "/uploads/gifcache/abc__cat.gif"
        );
        assert_eq!(
            canonicalize_gif_url("/uploads/gifcache/abc__cat.gif?preview=1&v=2"),
            "/uploads/gifcache/abc__cat.gif?v=2"
        );
    }

    #[test]
    fn media_picker_favorite_gifs_subtabs_and_lightweight_preview_keys() {
        let mut mp = MediaPickerState::default();
        let trend = GifItem {
            id: "TrEnd12345".into(),
            title: "trending".into(),
            url: "/uploads/gifcache/TrEnd12345__wave.gif".into(),
            preview_url: None,
            ..Default::default()
        };
        let fav = GifItem {
            id: "FaV9876543".into(),
            title: "favorite".into(),
            url: "/uploads/gifcache/FaV9876543__smile.gif".into(),
            preview_url: None,
            ..Default::default()
        };
        mp.trending_gifs = vec![trend.clone()];
        mp.set_favorite_gifs(vec![fav.clone()]);

        // Lightweight preview cache key always enforces ?preview=1 for /uploads/ paths
        assert_eq!(
            picker_gif_cache_key(&fav),
            "gif:/uploads/gifcache/FaV9876543__smile.gif?preview=1"
        );
        assert!(mp.is_favorited(
            "https://arlekin.com.ru:8443/uploads/gifcache/FaV9876543__smile.gif?preview=1"
        ));
        assert!(!mp.is_favorited(&trend.url));

        // Subtab switching with empty query
        assert_eq!(mp.visible_gifs().len(), 1);
        assert_eq!(mp.visible_gifs()[0].id, "TrEnd12345");
        mp.gif_subtab = GifPickerSubTab::Favorites;
        assert!(mp.is_showing_favorites());
        assert_eq!(mp.visible_gifs().len(), 1);
        assert_eq!(mp.visible_gifs()[0].id, "FaV9876543");

        // Non-empty query overrides subtab and shows search results
        mp.gif_query = "кот".into();
        assert!(!mp.is_showing_favorites());
        assert!(mp.visible_gifs().is_empty());
    }

    #[test]
    fn decode_picker_render_image_handles_png_and_bounds_animated_gif() {
        // 1. Oversized PNG scaled cleanly within max_dim
        let dyn_png = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            320,
            160,
            image::Rgba([0x30, 0x80, 0xF0, 0xFF]),
        ));
        let mut png_bytes = Vec::new();
        dyn_png
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode PNG");
        let png_img = decode_picker_render_image(
            &png_bytes,
            PICKER_STICKER_MAX_DIM,
            PICKER_STICKER_MAX_FRAMES,
            PICKER_STICKER_MAX_BYTES,
        )
        .expect("decode PNG");
        assert_eq!(png_img.frame_count(), 1);
        let sz = png_img.size(0);
        assert_eq!((u32::from(sz.width), u32::from(sz.height)), (128, 64));

        // 2. Multi-frame animated GIF downsampled + bounded cleanly with >= 20ms delays
        let mut gif_bytes = Vec::new();
        {
            use image::codecs::gif::GifEncoder;
            let mut enc = GifEncoder::new(&mut gif_bytes);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite)
                .expect("repeat");
            for i in 0..8 {
                let color = if i % 2 == 0 {
                    [230, 50, 90, 255]
                } else {
                    [40, 200, 120, 255]
                };
                let buf = image::RgbaImage::from_pixel(40, 40, image::Rgba(color));
                enc.encode_frame(Frame::from_parts(
                    buf,
                    0,
                    0,
                    Delay::from_numer_denom_ms(40, 1),
                ))
                .expect("encode frame");
            }
        }
        let anim_img = decode_picker_render_image(&gif_bytes, 40, 4, 2 * 1024 * 1024)
            .expect("decode bounded animated GIF");
        assert_eq!(anim_img.frame_count(), 4);
        // 8 frames x 40ms bucketed into 4 frames -> ~80ms per frame (>= 20ms)
        assert_eq!(Duration::from(anim_img.delay(0)), Duration::from_millis(80));
        assert!(!build_smiley_icon_paths(0.0, 0.0, 16.0).is_empty());
    }
}
