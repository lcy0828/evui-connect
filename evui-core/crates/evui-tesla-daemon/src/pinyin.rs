//! Pinyin to Chinese for the car keyboard: whole words, initials only (`cdz`), an unfinished last syllable (`shenzh`),
//! and whole sentences put together from the likeliest words.

use std::collections::HashSet;
use std::sync::LazyLock;

/// One reading per line, sorted: `chong'dian'zhuang<TAB>充电桩l`. The letter after a word is its frequency: `a` is the
/// rarest, each step is about twice as frequent.
static DICTIONARY: &str = include_str!("../assets/pinyin.txt");
static ENTRIES: LazyLock<Vec<(&str, &str)>> = LazyLock::new(|| DICTIONARY.lines().filter_map(|l| l.split_once('\t')).collect());

/// log2 of how many words the frequencies were counted over.
const CORPUS: i32 = 26;
const MAX_CANDIDATES: usize = 60;
/// Longer than any sentence worth typing in a car, and it bounds the search.
pub const MAX_INPUT: usize = 48;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub text: String,
    /// How much of the input it stands for; the rest stays to be converted.
    pub used: usize,
}

/// Loads the dictionary, so that the first key does not wait for it.
pub fn warm_up() {
    LazyLock::force(&ENTRIES);
}

/// All entries that start with the syllables matched so far.
#[derive(Clone, Copy)]
struct Node {
    lo: usize,
    hi: usize,
    /// Bytes of the key matched so far.
    len: usize,
}

const ROOT: fn() -> Node = || Node { lo: 0, hi: ENTRIES.len(), len: 0 };

impl Node {
    /// What the keys go on with, or `None` where a key ends.
    fn rest(self, at: usize) -> &'static str {
        let rest = &ENTRIES[at].0[self.len..];
        rest.strip_prefix('\'').unwrap_or(rest)
    }

    fn bound(self, below: impl Fn(&str) -> bool) -> usize {
        self.lo + ENTRIES[self.lo..self.hi].partition_point(|(key, _)| {
            let rest = &key[self.len..];
            below(rest.strip_prefix('\'').unwrap_or(rest))
        })
    }

    fn child(self, syllable: &str) -> Option<Node> {
        // Between two syllables stands `'`, which sorts before every letter.
        let past = |rest: &str| rest.strip_prefix(syllable).map_or(rest < syllable, |more| more.is_empty() || more.starts_with('\''));
        let (lo, hi) = (self.bound(|rest| rest < syllable), self.bound(past));
        let len = self.len + usize::from(self.len > 0) + syllable.len();
        (lo < hi).then_some(Node { lo, hi, len })
    }

    /// The syllables starting with `prefix` that some word goes on with.
    fn children(self, prefix: &str) -> Vec<(&'static str, Node)> {
        let mut out = Vec::new();
        let mut at = self.bound(|rest| rest < prefix);
        while at < self.hi && self.rest(at).starts_with(prefix) {
            let syllable = self.rest(at).split('\'').next().expect("split gives at least one");
            let Some(node) = self.child(syllable) else { break };
            at = node.hi;
            out.push((syllable, node));
        }
        out
    }

    /// The words that end exactly here.
    fn words(self) -> impl Iterator<Item = (&'static str, i32)> {
        let (key, words) = ENTRIES[self.lo];
        split_words(if key.len() == self.len { words } else { "" })
    }
}

fn split_words(line: &'static str) -> impl Iterator<Item = (&'static str, i32)> {
    line.split_inclusive(|c: char| c.is_ascii_lowercase()).map(|w| {
        let (word, level) = w.split_at(w.len() - 1);
        (word, i32::from(level.as_bytes()[0] - b'a'))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    /// Every syllable was typed in full.
    Whole,
    /// The last syllable is not finished.
    Partial,
    /// This many syllables are only their initial.
    Initials(i32),
}

/// Follows every word that starts at `at`. `seen` gets the node, where its reading ends, and how well it was typed.
fn walk(input: &str, at: usize, node: Node, initials: bool, how: Match, seen: &mut impl FnMut(Node, usize, Match)) {
    let at = at + input[at..].bytes().take_while(|b| *b == b'\'').count();
    let rest = &input[at..];
    let typed = rest.split('\'').next().expect("split gives at least one");
    for n in 1..=typed.len().min(6) {
        let syllable = match &typed[..n] {
            "lue" => "lve",
            "nue" => "nve",
            s => s,
        };
        if let Some(next) = node.child(syllable) {
            seen(next, at + n, how);
            walk(input, at + n, next, initials, how, seen);
        }
    }
    let first = initial(typed);
    if first.is_empty() {
        return;
    }
    if initials {
        let how = Match::Initials(if let Match::Initials(n) = how { n + 1 } else { 1 });
        for (syllable, next) in node.children(first) {
            if syllable != first {
                seen(next, at + first.len(), how);
                walk(input, at + first.len(), next, true, how, seen);
            }
        }
    }
    if how == Match::Whole && typed.len() == rest.len() && typed.len() < 6 {
        for (syllable, next) in node.children(typed) {
            if syllable != typed {
                seen(next, input.len(), Match::Partial);
            }
        }
    }
}

fn initial(s: &str) -> &str {
    let n = match s.as_bytes() {
        [b'z' | b'c' | b's', b'h', ..] => 2,
        [b, ..] if !b"aeiouv".contains(b) => 1,
        _ => 0,
    };
    &s[..n]
}

/// What the input could mean, the likeliest first. `input` holds lower-case letters, and `'` where the driver splits.
pub fn candidates(input: &str) -> Vec<Candidate> {
    debug_assert!(input.len() <= MAX_INPUT && input.bytes().all(|b| b.is_ascii_lowercase() || b == b'\''));
    if input.trim_matches('\'').is_empty() {
        return Vec::new();
    }
    // Initials are only considered where full syllables do not explain the input.
    let (typed_out, reached) = sentence(input, false);
    let complete = reached == input.len();
    let whole_sentence = if complete { Some(typed_out.clone()) } else { Some(sentence(input, true)).filter(|s| s.1 == input.len()).map(|s| s.0) };

    let mut whole: Vec<(i32, &str)> = Vec::new();
    let mut unfinished: Vec<(i32, &str)> = Vec::new();
    let mut longer: Vec<(i32, &str)> = Vec::new();
    let mut shorter: Vec<(usize, i32, &str)> = Vec::new();
    walk(input, 0, ROOT(), !complete, Match::Whole, &mut |node, end, how| {
        let malus = if let Match::Initials(_) = how { 3 } else { 0 };
        for (word, level) in node.words() {
            match how {
                _ if end < input.len() => shorter.push((end, level - malus, word)),
                Match::Whole => whole.push((level, word)),
                Match::Partial | Match::Initials(_) => unfinished.push((level, word)),
            }
        }
        if end == input.len() && how != Match::Partial {
            let ends_here = usize::from(ENTRIES[node.lo].0.len() == node.len);
            for (key, words) in &ENTRIES[node.lo + ends_here..node.hi] {
                let more = key[node.len..].matches('\'').count() as i32;
                longer.extend(split_words(words).map(|(word, level)| (level - 2 * more - malus, word)));
            }
        }
    });
    let by_level = |a: &(i32, &str), b: &(i32, &str)| b.0.cmp(&a.0);
    whole.sort_by(by_level);
    unfinished.sort_by(by_level);
    longer.sort_by(by_level);
    shorter.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));

    let mut out = Vec::new();
    let mut known = HashSet::new();
    let mut push = |text: &str, used: usize| {
        if out.len() < MAX_CANDIDATES && known.insert(text.to_owned()) {
            out.push(Candidate { text: text.to_owned(), used });
        }
    };
    let all = input.len();
    // With one syllable the driver is mostly after a character; guesses about what follows come later.
    let guesses = if whole.is_empty() { 12 } else { 6 };
    let front = whole.len().min(6);
    whole[..front].iter().for_each(|(_, w)| push(w, all));
    let sure = unfinished.partition_point(|(level, _)| *level >= 5);
    unfinished[..sure.min(24)].iter().for_each(|(_, w)| push(w, all));
    if let Some(sentence) = whole_sentence.filter(|_| whole.is_empty()) {
        push(&sentence, all);
    }
    unfinished[sure..].iter().take(12).for_each(|(_, w)| push(w, all));
    longer.iter().take(guesses).for_each(|(_, w)| push(w, all));
    whole[front..].iter().for_each(|(_, w)| push(w, all));
    if !complete && reached > 0 {
        push(&typed_out, reached);
    }
    shorter.iter().for_each(|(end, _, w)| push(w, *end));
    out
}

/// The likeliest words for as much of the input as can be explained, and where that ends.
fn sentence(input: &str, initials: bool) -> (String, usize) {
    // Cheapest way to get to each position: cost, where the last word started, and the word.
    let mut best: Vec<Option<(i32, usize, &str)>> = vec![None; input.len() + 1];
    best[0] = Some((0, 0, ""));
    for at in 0..input.len() {
        let Some((cost, ..)) = best[at] else { continue };
        walk(input, at, ROOT(), initials, Match::Whole, &mut |node, end, how| {
            let Some((word, level)) = node.words().max_by_key(|(_, level)| *level) else { return };
            let guessed = match how {
                Match::Whole => 0,
                Match::Partial => 4,
                Match::Initials(n) => 6 * n,
            };
            let cost = cost + CORPUS - level + guessed;
            if best[end].is_none_or(|(known, ..)| cost < known) {
                best[end] = Some((cost, at, word));
            }
        });
    }
    let reached = (0..=input.len()).rev().find(|i| best[*i].is_some()).expect("the start is always reached");
    let mut words = Vec::new();
    let mut at = reached;
    while let Some((_, from, word)) = best[at].filter(|_| at > 0) {
        words.push(word);
        at = from;
    }
    words.reverse();
    (words.concat(), reached)
}

/// The input as it is shown: `chong'dian'zh`.
pub fn spelled(input: &str) -> String {
    let mut best: Vec<Option<(u32, usize)>> = vec![None; input.len() + 1];
    best[0] = Some((0, 0));
    for at in 0..input.len() {
        let Some((cost, _)) = best[at] else { continue };
        let typed = input[at..].split('\'').next().expect("split gives at least one");
        let mut reach = |n: usize, price: u32| {
            if n > 0 && best[at + n].is_none_or(|(known, _)| cost + price < known) {
                best[at + n] = Some((cost + price, at));
            }
        };
        if typed.is_empty() {
            reach(1, 0);
        }
        for n in 1..=typed.len().min(6) {
            if ROOT().child(&typed[..n]).is_some() || matches!(&typed[..n], "lue" | "nue") {
                reach(n, 10);
            } else if at + n == input.len() && !ROOT().children(&typed[..n]).is_empty() {
                reach(n, 14);
            }
        }
        reach(initial(typed).len(), 30);
        reach(usize::from(!typed.is_empty()), 90);
    }
    let mut parts = Vec::new();
    let mut at = input.len();
    while at > 0 {
        let from = best[at].expect("every letter can stand alone").1;
        parts.push(input[from..at].trim_matches('\''));
        at = from;
    }
    parts.reverse();
    let mut shown = parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("'");
    if input.ends_with('\'') {
        shown.push('\'');
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(input: &str) -> Vec<String> {
        candidates(input).into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn the_dictionary_is_sorted_and_every_word_has_its_syllables() {
        assert!(ENTRIES.len() > 80_000);
        assert!(ENTRIES.windows(2).all(|w| w[0].0 < w[1].0), "lookups are binary searches");
        for (key, words) in ENTRIES.iter() {
            for (word, _) in split_words(words) {
                assert_eq!(word.chars().count(), key.split('\'').count(), "{key} {word}");
            }
        }
    }

    #[test]
    fn what_drivers_search_for_comes_first() {
        for (typed, wanted) in [
            ("chongdianzhuang", "充电桩"),
            ("cdz", "充电桩"),
            ("chongdzh", "充电桩"),
            ("tcc", "停车场"),
            ("tingchechang", "停车场"),
            ("fuwuqu", "服务区"),
            ("shenzhen", "深圳"),
            ("shenzhenbeizhan", "深圳北站"),
            ("beij", "北京"),
            ("shanghaihongqiao", "上海虹桥"),
            ("chongqing", "重庆"),
            ("yinhang", "银行"),
            ("xi'an", "西安"),
            ("nihao", "你好"),
            ("nh", "你好"),
            ("womxianzaichufa", "我们现在出发"),
            ("wojintianwanshanghuijia", "我今天晚上回家"),
            ("lvyou", "旅游"),
            ("lueduo", "掠夺"),
        ] {
            assert_eq!(texts(typed)[0], wanted, "{typed}: {:?}", &texts(typed)[..texts(typed).len().min(8)]);
        }
        for (typed, wanted) in [("xian", "西安"), ("chongdian", "充电桩"), ("hz", "杭州"), ("sz", "深圳"), ("fangan", "方案")] {
            let shown = texts(typed);
            assert!(shown.iter().take(12).any(|t| t == wanted), "{typed}: {:?}", &shown[..shown.len().min(12)]);
        }
    }

    #[test]
    fn a_shorter_word_leaves_the_rest_to_be_converted() {
        let all = candidates("nanshangongyuan");
        assert_eq!(all[0], Candidate { text: "南山公园".into(), used: 15 });
        assert!(all.contains(&Candidate { text: "南山".into(), used: 7 }));
        assert!(all.contains(&Candidate { text: "南".into(), used: 3 }));
        // Initials after full syllables, or in between.
        assert_eq!(texts("woyaoqucdz")[0], "我要去充电桩");
        assert!(candidates("woyaoqucdz").iter().any(|c| c.text == "我要去" && c.used == 7), "{:?}", candidates("woyaoqucdz"));
        assert!(candidates("'").is_empty() && candidates("").is_empty());
        for junk in ["v", "vvvv", "iiii", "qqqqqqqqqqqqqqqq", "zhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzhzh"] {
            assert!(candidates(junk).iter().all(|c| c.used <= junk.len() && c.used > 0));
        }
    }

    #[test]
    fn shows_where_the_syllables_are() {
        for (typed, shown) in [
            ("chongdianzh", "chong'dian'zh"),
            ("cdz", "c'd'z"),
            ("xian", "xian"),
            ("xi'an", "xi'an"),
            ("xi'", "xi'"),
            ("nihaom", "ni'hao'm"),
            ("viv", "v'i'v"),
        ] {
            assert_eq!(spelled(typed), shown);
        }
    }

    /// Run with `cargo test --release -- --ignored --nocapture speed`.
    #[test]
    #[ignore = "prints timings"]
    fn speed() {
        let t = std::time::Instant::now();
        warm_up();
        println!("load {:?}", t.elapsed());
        for typed in ["s", "sh", "shi", "sz", "cdz", "zssj", "ssss", "zzzzzzzz", "shenzhen", "wojintianwanshanghuijia", "woyaoqucdzchongdianyihuizaizou", "sssssssssssssssssssssssssssssssssssssss"] {
            let t = std::time::Instant::now();
            let c = candidates(typed);
            println!("{typed}: {:?} {:?}", t.elapsed(), c.iter().take(9).map(|c| c.text.as_str()).collect::<Vec<_>>());
        }
    }
}
