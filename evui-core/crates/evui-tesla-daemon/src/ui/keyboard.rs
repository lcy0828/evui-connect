//! Draws the keyboard. It has the same width in both window sizes, so the keys stay where the hand knows them.

use tiny_skia::{Color, PathBuilder, Rect};

use super::{BRAND, Canvas, Rendered, Theme, UiAction, rounded, text_width, theme};
use crate::keyboard::{Key, KeyboardView, Pad, Shift, Stage, Voice};

/// As wide as the split view.
const WIDTH: f32 = 1180.0;
const PAD: f32 = 12.0;
const GAP: f32 = 8.0;
const KEY_H: f32 = 80.0;
const TOP_H: f32 = 100.0;
const HEIGHT: f32 = PAD * 2.0 + TOP_H + 4.0 * (GAP + KEY_H);
const SIDE_W: f32 = 88.0;
const WORD_SIZE: f32 = 36.0;
const WORD_PAD: f32 = 22.0;

fn word_width(word: &str, room: f32) -> f32 {
    (text_width(word, WORD_SIZE) + WORD_PAD * 2.0).min(room)
}

/// Next to the words are the way out, more words, and the microphone.
fn words_room(can_speak: bool) -> f32 {
    WIDTH - PAD * 2.0 - if can_speak { 3.0 } else { 2.0 } * (SIDE_W + GAP)
}

/// How many of these fit into the row; at least one if there is any.
pub fn fitting_words(words: &[String], can_speak: bool) -> usize {
    let room = words_room(can_speak);
    let mut used = 0.0;
    let fit = words.iter().take_while(|w| { used += word_width(w, room); used <= room }).count();
    fit.max(usize::from(!words.is_empty()))
}

enum Face {
    Text(String),
    Delete,
}

struct Cap {
    key: Key,
    face: Face,
    /// In widths of a letter key.
    wide: f32,
}

fn cap(key: Key, label: &str, wide: f32) -> Cap {
    Cap { key, face: Face::Text(label.to_owned()), wide }
}

fn signs(row: &str) -> Vec<Cap> {
    row.chars().map(|c| cap(Key::Sign(c), &c.to_string(), 1.0)).collect()
}

fn rows(view: &KeyboardView) -> [Vec<Cap>; 4] {
    let letters = |row: &str| -> Vec<Cap> {
        row.chars()
            .map(|c| {
                let shown = if view.shift == Shift::Off { c } else { c.to_ascii_uppercase() };
                cap(Key::Letter(c), &shown.to_string(), 1.0)
            })
            .collect()
    };
    let delete = || Cap { key: Key::Backspace, face: Face::Delete, wide: 1.5 };
    let with = |mut row: Vec<Cap>, last: Cap| {
        row.push(last);
        row
    };
    let chinese = view.pad == Pad::Chinese;
    match view.pad {
        Pad::Chinese | Pad::Latin => {
            let mut third = vec![match view.shift {
                _ if chinese => cap(Key::Split, "分词", 1.5),
                Shift::Locked => cap(Key::Shift, "锁定", 1.5),
                _ => cap(Key::Shift, "大写", 1.5),
            }];
            third.extend(letters("zxcvbnm"));
            [
                letters("qwertyuiop"),
                letters("asdfghjkl"),
                with(third, delete()),
                vec![
                    cap(Key::Signs, "?123", 1.5),
                    cap(Key::Language, if chinese { "中文" } else { "英文" }, 1.5),
                    cap(Key::Space, "空格", 4.0),
                    if chinese { cap(Key::Sign('，'), "，", 1.0) } else { cap(Key::Sign('.'), ".", 1.0) },
                    cap(Key::Enter, view.enter, 2.0),
                ],
            ]
        }
        Pad::Signs => [
            signs("1234567890"),
            signs("@#%&*-+()/"),
            with(signs("，。？！：、._"), Cap { wide: 2.0, ..delete() }),
            vec![cap(Key::Letters, "返回", 1.5), cap(Key::Space, "空格", 6.5), cap(Key::Enter, view.enter, 2.0)],
        ],
        Pad::Digits | Pad::Dial => {
            let [third, last] = if view.pad == Pad::Dial { ["789+", "*0#"] } else { ["789-", ",0."] };
            [
                with(signs("123"), Cap { wide: 1.0, ..delete() }),
                with(signs("456"), cap(Key::Space, "空格", 1.0)),
                signs(third),
                with(signs(last), cap(Key::Enter, view.enter, 1.0)),
            ]
        }
    }
}

pub fn render_keyboard(view: &KeyboardView, dark: bool) -> Rendered {
    let t = theme(dark);
    let mut c = Canvas::new(WIDTH as u32, HEIGHT as u32);
    // Round at the top only: it stands on the window's lower edge.
    c.fill(&rounded(0.0, 0.0, WIDTH, HEIGHT * 2.0, 28.0), t.keys.board);
    if let Some(voice) = &view.voice {
        draw_voice(&mut c, view, voice, t);
        return c.finish();
    }
    draw_top(&mut c, view, t);
    let inner = WIDTH - PAD * 2.0;
    let unit = (inner - 9.0 * GAP) / 10.0;
    for (i, row) in rows(view).into_iter().enumerate() {
        let y = PAD + TOP_H + GAP + i as f32 * (KEY_H + GAP);
        let digits = matches!(view.pad, Pad::Digits | Pad::Dial);
        let width = |cap: &Cap| if digits { (inner - 3.0 * GAP) / 4.0 } else { unit * cap.wide + GAP * (cap.wide - 1.0) };
        let total: f32 = row.iter().map(width).sum::<f32>() + GAP * (row.len() - 1) as f32;
        let mut x = PAD + (inner - total) / 2.0;
        for cap in row {
            let w = width(&cap);
            draw_key(&mut c, view, &cap, [x, y, w], t);
            // The gaps belong to the keys next to them: nothing is typed between two keys by accident, and none is missed.
            c.hits.push((Rect::from_xywh(x - GAP / 2.0, y - GAP / 2.0, w + GAP, KEY_H + GAP).expect("a key"), UiAction::Key(cap.key)));
            x += w + GAP;
        }
    }
    c.finish()
}

fn draw_key(c: &mut Canvas, view: &KeyboardView, cap: &Cap, [x, y, w]: [f32; 3], t: &Theme) {
    let types = matches!(cap.key, Key::Letter(_) | Key::Sign(_) | Key::Space);
    let held = cap.key == Key::Shift && view.shift != Shift::Off;
    let (face, ink) = match cap.key {
        k if view.pressed.contains(&k) => (t.keys.pressed, t.text),
        Key::Enter => (*BRAND, Color::WHITE),
        _ if held => (t.text, t.card),
        _ if types => (t.keys.typing, t.text),
        _ => (t.keys.other, t.text),
    };
    c.fill(&rounded(x, y, w, KEY_H, 16.0), face);
    match &cap.face {
        Face::Text(label) => {
            let size = if label.is_ascii() && label.len() == 1 { 38.0 } else { 30.0 };
            c.label(label, size, [x, y, w, KEY_H], ink);
        }
        Face::Delete => {
            let (x, y) = (x + (w - 52.0) / 2.0, y + (KEY_H - 44.0) / 2.0);
            let mut p = PathBuilder::new();
            p.move_to(x + 17.0, y + 7.0);
            for (dx, dy) in [(47.0, 7.0), (47.0, 37.0), (17.0, 37.0), (4.0, 22.0)] {
                p.line_to(x + dx, y + dy);
            }
            p.close();
            for (x1, y1, x2, y2) in [(25.0, 16.0, 37.0, 28.0), (37.0, 16.0, 25.0, 28.0)] {
                p.move_to(x + x1, y + y1);
                p.line_to(x + x2, y + y2);
            }
            c.stroke(&p.finish().expect("an outline"), ink, 3.5);
        }
    }
}

/// Read at a glance from the driver's seat, and hit without aiming.
fn draw_voice(c: &mut Canvas, view: &KeyboardView, voice: &Voice, t: &Theme) {
    let (line, words) = match &voice.stage {
        Stage::Opening => ("正在打开手机的麦克风", ""),
        Stage::Preparing(why) => ("手机还没准备好", why.as_str()),
        Stage::Listening => ("请说话，手机在听", voice.text.as_str()),
        Stage::Thinking => ("正在识别", voice.text.as_str()),
        Stage::Found => ("马上搜索", voice.text.as_str()),
        Stage::Failed(why) => ("这次没有成功", why.as_str()),
    };
    let heard = matches!(voice.stage, Stage::Listening | Stage::Thinking | Stage::Found) && !words.is_empty();
    let words = match voice.stage {
        Stage::Listening if words.is_empty() => if voice.then_search { "说完停一下，会自动搜索" } else { "说完停一下，字会填进输入框" },
        _ => words,
    };
    let (size, ink) = match voice.stage {
        _ if heard => (60.0, t.text),
        Stage::Failed(_) => (38.0, t.text),
        _ => (38.0, t.muted),
    };
    let mut centred = |s: &str, y: f32, size: f32, ink| c.text(s, (WIDTH - text_width(s, size)) / 2.0, y, size, ink);
    centred(line, 44.0, 30.0, t.muted);
    let mut lines = super::wrap(words, size, WIDTH - 160.0);
    if lines.len() > 2 {
        // The newest words tell the driver whether the phone keeps up.
        lines.drain(..lines.len() - 2);
    }
    let top = if lines.len() > 1 { 100.0 } else { 116.0 };
    for (i, l) in lines.iter().enumerate() {
        centred(l, top + i as f32 * size * 1.3, size, ink);
    }
    if voice.stage == Stage::Listening {
        let swing = 8.0 + f32::from(voice.level) / 8.0 * 56.0;
        for (i, share) in [0.45, 0.8, 1.0, 0.7, 0.4].into_iter().enumerate() {
            let h = 12.0 + swing * share;
            c.fill(&rounded((WIDTH - 108.0) / 2.0 + i as f32 * 24.0, 300.0 - h / 2.0, 12.0, h, 6.0), *BRAND);
        }
    }
    let (back, next) = match voice.stage {
        Stage::Found => ("改一改", Some((Key::Enter, "现在搜"))),
        Stage::Failed(_) => ("打字", Some((Key::Speak, "再说一次"))),
        Stage::Listening => ("打字", Some((Key::Finish, "说完了"))),
        _ => ("取消", None),
    };
    let (y, h) = (HEIGHT - PAD - 104.0, 104.0);
    let w = if next.is_some() { (WIDTH - PAD * 2.0 - GAP) / 2.0 } else { WIDTH - PAD * 2.0 };
    for (i, (key, label)) in std::iter::once((Key::Type, back)).chain(next).enumerate() {
        let x = PAD + i as f32 * (w + GAP);
        let (face, ink) = match i {
            _ if view.pressed.contains(&key) => (t.keys.pressed, t.text),
            0 => (t.keys.typing, t.text),
            _ => (*BRAND, Color::WHITE),
        };
        c.fill(&rounded(x, y, w, h, 20.0), face);
        c.label(label, 34.0, [x, y, w, h], ink);
        c.hits.push((Rect::from_xywh(x, y, w, h).expect("a button"), UiAction::Key(key)));
    }
}

/// What has been typed, the words to choose from, and the way out.
fn draw_top(c: &mut Canvas, view: &KeyboardView, t: &Theme) {
    let (left, room) = (PAD + WORD_PAD, words_room(view.can_speak));
    let empty = view.text.is_empty() && view.spelling.is_empty();
    if empty {
        c.text(&super::ellipsize(&view.hint, 26.0, room - WORD_PAD), left, PAD, 26.0, t.muted);
    } else {
        // The end is where the driver is writing.
        let room = room - WORD_PAD - text_width(&view.spelling, 26.0);
        let mut text = view.text.as_str();
        while text_width(text, 26.0) > room && !text.is_empty() {
            text = &text[text.chars().next().map_or(0, char::len_utf8)..];
        }
        let used = c.text(text, left, PAD, 26.0, t.text);
        c.text(&view.spelling, left + used, PAD, 26.0, t.blue);
    }
    let mut x = PAD;
    for (i, word) in view.words.iter().enumerate() {
        let w = word_width(word, room);
        let ink = if i == 0 && view.first_is_next { t.blue } else { t.text };
        c.text(&super::ellipsize(word, WORD_SIZE, w - WORD_PAD * 2.0 + 1.0), x + WORD_PAD, PAD + 40.0, WORD_SIZE, ink);
        c.hits.push((Rect::from_xywh(x, 0.0, w, PAD + TOP_H).expect("a word"), UiAction::Key(Key::Word(i))));
        x += w;
    }
    let mut side = |key: Key, x: f32, lines: [(f32, f32); 3]| {
        let face = if view.pressed.contains(&key) { t.keys.pressed } else { t.keys.other };
        c.fill(&rounded(x, PAD + 4.0, SIDE_W, 88.0, 16.0), face);
        let mut p = PathBuilder::new();
        for (i, (dx, dy)) in lines.into_iter().enumerate() {
            let at = (x + 22.0 + dx, PAD + 26.0 + dy);
            if i == 0 { p.move_to(at.0, at.1) } else { p.line_to(at.0, at.1) }
        }
        c.stroke(&p.finish().expect("an arrow"), t.text, 4.0);
        c.hits.push((Rect::from_xywh(x - GAP / 2.0, 0.0, SIDE_W + GAP, PAD + TOP_H).expect("a side key"), UiAction::Key(key)));
    };
    let last = WIDTH - PAD - SIDE_W;
    side(Key::Hide, last, [(8.0, 15.0), (22.0, 29.0), (36.0, 15.0)]);
    let speak = last - GAP - SIDE_W;
    if view.more_words {
        side(Key::MoreWords, if view.can_speak { speak - GAP - SIDE_W } else { speak }, [(15.0, 8.0), (29.0, 22.0), (15.0, 36.0)]);
    }
    if view.can_speak {
        let face = if view.pressed.contains(&Key::Speak) { t.keys.pressed } else { *BRAND };
        c.fill(&rounded(speak, PAD + 4.0, SIDE_W, 88.0, 16.0), face);
        let (x, y, white) = (speak + 22.0, PAD + 26.0, Color::WHITE);
        c.fill(&rounded(x + 14.0, y, 16.0, 27.0, 8.0), white);
        let mut p = PathBuilder::new();
        p.move_to(x + 7.0, y + 20.0);
        p.cubic_to(x + 7.0, y + 40.0, x + 37.0, y + 40.0, x + 37.0, y + 20.0);
        p.move_to(x + 22.0, y + 35.0);
        p.line_to(x + 22.0, y + 43.0);
        c.stroke(&p.finish().expect("a stand"), white, 4.0);
        c.hits.push((Rect::from_xywh(speak - GAP / 2.0, 0.0, SIDE_W + GAP, PAD + TOP_H).expect("the microphone"), UiAction::Key(Key::Speak)));
    }
}

#[cfg(test)]
mod tests {
    use evui_media_bus::{Speech, TextEditor};

    use super::*;
    use crate::keyboard::Keyboard;

    /// With `EVUI_UI_DUMP=<dir>` it also writes pictures.
    #[test]
    fn every_key_can_be_hit_and_every_spot_belongs_to_one_key() {
        let editor = |kind: &str, action: &str, app: &str| TextEditor {
            kind: kind.into(),
            action: action.into(),
            hint: Some("搜索地点".into()),
            app: Some(app.into()),
            hears: true,
        };
        let mut typing = Keyboard::new(editor("text", "search", "com.autonavi.minimap"), vec!["深圳北站".into()]);
        let start = typing.view();
        "nanshan".chars().for_each(|c| drop(typing.press(Key::Letter(c))));
        typing.press(Key::Space);
        "gongyuan".chars().for_each(|c| drop(typing.finger_down(0, Key::Letter(c))));
        let chinese = typing.view();
        typing.press(Key::Space);
        typing.press(Key::Signs);
        let signs = typing.view();
        let mut latin = Keyboard::new(editor("password", "next", "a"), vec![]);
        latin.press(Key::Letter('a'));
        latin.press(Key::Shift);
        let mut long = Keyboard::new(editor("text", "none", "a"), vec![]);
        "jintianwanshanghuijiachifan".chars().for_each(|c| drop(long.press(Key::Letter(c))));
        let speaking = |steps: Vec<Speech>, fails: bool| {
            let mut k = Keyboard::new(editor("text", "search", "com.autonavi.minimap"), vec![]);
            k.press(Key::Speak);
            for s in steps {
                k.on_speech(s);
            }
            if fails {
                k.out_of_patience();
            }
            k.view()
        };
        let listening = |level: f32, text: &str| Speech::Listening { level: Some(level), text: (!text.is_empty()).then(|| text.to_owned()) };
        let views = [
            ("语音-打开中", speaking(vec![], false)),
            ("语音-等说话", speaking(vec![listening(0.1, "")], false)),
            ("语音-在听", speaking(vec![listening(0.7, "虹桥火车站")], false)),
            ("语音-长句", speaking(vec![listening(0.4, "从深圳北站出发去广州白云机场中间在虎门服务区停一下充个电然后继续走")], false)),
            ("语音-马上搜索", speaking(vec![Speech::Heard("虹桥火车站".into())], false)),
            ("语音-没听到", speaking(vec![listening(0.0, "")], true)),
            ("语音-没权限", speaking(vec![Speech::Failed("请先在手机 EVUI「设备与权限」中授予麦克风权限".into())], false)),
            ("键盘-刚打开", start),
            ("键盘-拼音", chinese),
            ("键盘-符号", signs),
            ("键盘-密码", latin.view()),
            ("键盘-长句", long.view()),
            ("键盘-数字", Keyboard::new(editor("number", "done", "a"), vec![]).view()),
            ("键盘-电话", Keyboard::new(editor("phone", "done", "a"), vec![]).view()),
        ];
        for (name, view, dark) in views.into_iter().flat_map(|(name, view)| [(format!("{name}-夜间"), view.clone(), true), (format!("{name}-白天"), view, false)]) {
            let r = render_keyboard(&view, dark);
            assert_eq!((f32::from(r.width), f32::from(r.height)), (WIDTH, HEIGHT));
            for (i, (a, key)) in r.hits.iter().enumerate() {
                assert!(a.width() >= 76.0 && a.height() >= 76.0, "{name}: {key:?} is too small to hit");
                assert!(a.left() >= 0.0 && a.right() <= WIDTH && a.top() >= 0.0 && a.bottom() <= HEIGHT, "{name}: {key:?} is outside");
                for (b, other) in &r.hits[i + 1..] {
                    let overlap = (a.right().min(b.right()) - a.left().max(b.left())).min(a.bottom().min(b.bottom()) - a.top().max(b.top()));
                    assert!(overlap < 0.1, "{name}: {key:?} covers {other:?}");
                }
            }
            if let Some(dir) = std::env::var_os("EVUI_UI_DUMP") {
                let mut px = r.pixels;
                px.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
                let size = tiny_skia::IntSize::from_wh(r.width.into(), r.height.into()).unwrap();
                tiny_skia::Pixmap::from_vec(px, size).unwrap().save_png(std::path::Path::new(&dir).join(format!("{name}.png"))).unwrap();
            }
        }
    }
}
