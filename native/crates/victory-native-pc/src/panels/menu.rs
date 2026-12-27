//! The player's settings on a panel: where the choice stands, what a key does to it, and how it looks. What comes of a change is not done here:
//! every key is answered with what is to be done ([`Act`]).
use std::time::{Duration, Instant};

use super::page::*;

/// How many lines there are for settings; with more of them the page moves along.
const LINES: usize = 14;
/// A value stands for so long before it counts: whoever goes through many of them means the last one.
const RESTS: Duration = Duration::from_millis(450);

#[derive(Clone, PartialEq, Debug)]
pub(super) enum Is {
    /// One of several, and which. The first is what it is if the player says nothing.
    One { of: Vec<String>, at: usize },
    /// A key, or a button of the mouse.
    Key(String),
    /// It does something when it is told to.
    Does,
    /// An environment variable says it.
    Fixed { value: String, by: &'static str },
}

#[derive(Clone, PartialEq, Debug)]
pub(super) struct Item {
    pub(super) key: &'static str,
    pub(super) label: &'static str,
    pub(super) about: String,
    /// What there is to say of when a change counts; nothing: at once.
    pub(super) when: Option<&'static str>,
    pub(super) is: Is,
}

/// One of the menu's pages.
#[derive(Clone, PartialEq, Debug)]
pub(super) struct Leaf {
    pub(super) name: &'static str,
    pub(super) items: Vec<Item>,
}

/// What the player wants of the menu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Do {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
    LeafBefore,
    LeafAfter,
}

/// What comes of it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Act {
    /// A setting gets another value: which one of [`Is::One`].
    Set { key: &'static str, to: usize },
    /// A control gets a key; none: it has none any more.
    Bind { key: &'static str, to: Option<u8> },
    /// An [`Is::Does`] was told to.
    Told(&'static str),
    /// The next key is for a control, whatever it is; or not any more.
    Listen(bool),
    Close,
}

const ESCAPE: u8 = 0x1b;
const DELETE: u8 = 0x2e;

pub(super) struct Menu {
    leaves: Vec<Leaf>,
    leaf: usize,
    /// For each leaf: the item the player is at, and the first one that is seen.
    places: Vec<(usize, usize)>,
    /// The item the player is at has got another value, and nobody knows of it yet: since when.
    changed: Option<Instant>,
    listening: bool,
    /// What there is to say of the last change, and whether it went wrong.
    said: Option<(String, bool)>,
}

impl Menu {
    pub(super) fn new(leaves: Vec<Leaf>) -> Menu {
        let places = vec![(0, 0); leaves.len()];
        Menu { leaves, leaf: 0, places, changed: None, listening: false, said: None }
    }

    /// The settings as they are by now. The player stays where they are.
    pub(super) fn renew(&mut self, leaves: Vec<Leaf>) {
        self.places.resize(leaves.len(), (0, 0));
        self.leaves = leaves;
        self.leaf = self.leaf.min(self.leaves.len().saturating_sub(1));
        for (leaf, place) in self.leaves.iter().zip(&mut self.places) {
            place.0 = place.0.min(leaf.items.len().saturating_sub(1));
        }
        self.changed = None;
    }

    /// How it went with a change.
    pub(super) fn went(&mut self, key: &str, how: Result<(), String>) {
        let label = self.leaves.iter().flat_map(|leaf| &leaf.items).find(|item| item.key == key).map_or("", |item| item.label);
        let here = self.item().filter(|item| item.key == key).map(|item| item.when.unwrap_or_default());
        self.said = match (how, here) {
            (Err(why), _) => Some((format!("{label}: {why}"), true)),
            (Ok(()), Some(when)) => Some((format!("Kept. {when}").trim_end().to_owned(), false)),
            // (The player has gone on already.)
            (Ok(()), None) => return,
        };
    }

    /// Something is wrong that the player should know of.
    pub(super) fn tells(&mut self, wrong: String) {
        self.said = Some((wrong, true));
    }

    /// The next key is for a control.
    pub(super) fn listens(&self) -> bool {
        self.listening
    }

    fn item(&mut self) -> Option<&mut Item> {
        let at = self.places.get(self.leaf)?.0;
        self.leaves.get_mut(self.leaf)?.items.get_mut(at)
    }

    /// The value that nobody knows of yet, if it has stood long enough.
    pub(super) fn due(&mut self, now: Instant) -> Option<Act> {
        self.changed.filter(|&since| now.saturating_duration_since(since) >= RESTS)?;
        self.settle()
    }

    /// ... or at once.
    pub(super) fn settle(&mut self) -> Option<Act> {
        self.changed.take()?;
        let item = self.item()?;
        if let Is::One { at, .. } = item.is { Some(Act::Set { key: item.key, to: at }) } else { None }
    }

    pub(super) fn act(&mut self, what: Do, now: Instant) -> Vec<Act> {
        let mut acts = Vec::new();
        if !matches!(what, Do::Left | Do::Right | Do::Enter) {
            acts.extend(self.settle());
        }
        self.said = None;
        match what {
            Do::Up | Do::Down => self.go(what == Do::Down),
            Do::LeafBefore | Do::LeafAfter => {
                let n = self.leaves.len().max(1);
                self.leaf = (self.leaf + if what == Do::LeafAfter { 1 } else { n - 1 }) % n;
            }
            Do::Back => acts.push(Act::Close),
            Do::Left | Do::Right | Do::Enter => acts.extend(self.turn(what, now)),
        }
        acts
    }

    fn go(&mut self, down: bool) {
        let (Some(leaf), Some((at, top))) = (self.leaves.get(self.leaf), self.places.get_mut(self.leaf)) else { return };
        let n = leaf.items.len().max(1);
        *at = (*at + if down { 1 } else { n - 1 }) % n;
        *top = (*top).clamp((*at + 1).saturating_sub(LINES), *at);
    }

    /// Something is done to the item the player is at.
    fn turn(&mut self, what: Do, now: Instant) -> Option<Act> {
        let item = self.item()?;
        let key = item.key;
        match &mut item.is {
            Is::One { of, at } => {
                let n = of.len().max(1);
                *at = (*at + if what == Do::Left { n - 1 } else { 1 }) % n;
                self.changed = Some(now);
                None
            }
            Is::Key(_) if what == Do::Enter => {
                self.listening = true;
                Some(Act::Listen(true))
            }
            Is::Does if what == Do::Enter => Some(Act::Told(key)),
            Is::Fixed { by, .. } => {
                let said = format!("{by} in the environment says it; it is not changed here.");
                self.said = Some((said, true));
                None
            }
            Is::Key(_) | Is::Does => None,
        }
    }

    /// The key that was waited for: a key's or a mouse button's number.
    pub(super) fn heard(&mut self, vk: u8) -> Vec<Act> {
        self.listening = false;
        let mut acts = vec![Act::Listen(false)];
        match (self.item().map(|item| item.key), vk) {
            (_, ESCAPE) => self.said = Some(("It stays as it was.".into(), false)),
            (Some(key), DELETE) => acts.push(Act::Bind { key, to: None }),
            (Some(key), vk) => acts.push(Act::Bind { key, to: Some(vk) }),
            (None, _) => {}
        }
        acts
    }

    pub(super) fn page(&self) -> Page {
        const WIDTH: f32 = 46.0;
        const MARGIN: f32 = 1.2;
        const INSIDE: f32 = WIDTH - 2.0 * MARGIN;
        const HIGH: f32 = 1.75;
        let mut p = Page::wide(WIDTH);
        let y = p.more(3.0);
        p.fill([0.0, y], [WIDTH, 3.0], HEAD);
        p.words([MARGIN, y], [10.0, 3.0], "Settings", How::of(TEXT).em(1.45).bold());
        let mut x = WIDTH - MARGIN;
        for (i, leaf) in self.leaves.iter().enumerate().rev() {
            let wide = 0.62 * leaf.name.chars().count() as f32 + 1.4;
            x -= wide;
            let this = i == self.leaf;
            let how = How::of(if this { TEXT } else { QUIET }).at(Side::Middle);
            p.words([x, y], [wide, 3.0], leaf.name, if this { how.bold() } else { how });
            if this {
                p.fill([x + 0.4, y + 2.86], [wide - 0.8, 0.14], ACCENT);
            }
        }
        p.more(0.5);
        let (items, (at, top)) = match (self.leaves.get(self.leaf), self.places.get(self.leaf)) {
            (Some(leaf), Some(&place)) => (&leaf.items[..], place),
            _ => (&[][..], (0, 0)),
        };
        for line in 0..LINES {
            let y = p.more(HIGH);
            let Some(item) = items.get(top + line) else { continue };
            let this = top + line == at;
            if this {
                p.fill([0.5, y], [WIDTH - 1.0, HIGH], CHOSEN);
                p.fill([0.5, y], [0.22, HIGH], ACCENT);
            }
            let label = How::of(if this { TEXT } else { QUIET });
            p.words([MARGIN, y], [24.0, HIGH], item.label, if this { label.bold() } else { label });
            let (value, colour) = match &item.is {
                _ if this && self.listening => ("press a key or a mouse button".into(), WARN),
                // (What nobody chose stands back.)
                Is::One { of, at } => (of.get(*at).cloned().unwrap_or_default(), if *at == 0 { QUIET } else { VALUE }),
                Is::Key(key) => (key.clone(), VALUE),
                Is::Does => ("Enter".into(), QUIET),
                Is::Fixed { value, .. } => (value.clone(), QUIET),
            };
            let room = ([25.6, y], [INSIDE - 24.4 - 1.5, HIGH]);
            p.words(room.0, room.1, value, How::of(if this && colour == QUIET { TEXT } else { colour }).at(Side::Right));
            if this && matches!(item.is, Is::One { .. }) {
                p.words([24.2, y], [1.2, HIGH], "\u{2039}", How::of(ACCENT).em(1.3).bold());
                p.words([WIDTH - MARGIN - 1.2, y], [1.2, HIGH], "\u{203a}", How::of(ACCENT).em(1.3).bold().at(Side::Right));
            }
        }
        // How far along the page is, at its right side.
        if items.len() > LINES {
            let (all, high) = (LINES as f32 * HIGH, items.len() as f32);
            let from = p.size[1] - all;
            p.fill([WIDTH - 0.32, from], [0.12, all], LINE);
            p.fill([WIDTH - 0.32, from + all * top as f32 / high], [0.12, all * LINES as f32 / high], EDGE);
        }
        p.more(0.4);
        p.rule(MARGIN);
        p.more(0.35);
        let y = p.more(2.9);
        let item = items.get(at);
        p.words([MARGIN, y], [INSIDE, 2.9], item.map_or("", |i| &i.about), How::of(TEXT).wrap());
        let y = p.more(1.5);
        let when = || item.and_then(|i| i.when).map(|when| (when.to_owned(), QUIET));
        let said = self.said.as_ref().map(|(text, wrong)| (text.clone(), if *wrong { BAD } else { GOOD }));
        if let Some((text, colour)) = said.or_else(when) {
            p.words([MARGIN, y], [INSIDE, 1.5], text, How::of(colour));
        }
        p.more(0.3);
        let y = p.more(2.0);
        p.fill([0.0, y], [WIDTH, 2.0], HEAD);
        let keys = match item.map(|i| &i.is) {
            _ if self.listening => "Esc  as it was      Delete  no key",
            Some(Is::Key(_)) => "Up/Down  move      Enter  another key      Tab  next page      Esc  close",
            Some(Is::Does) => "Up/Down  move      Enter  do it      Tab  next page      Esc  close",
            _ => "Up/Down  move      Left/Right  change      Tab  next page      Esc  close",
        };
        p.words([MARGIN, y], [INSIDE, 2.0], keys, How::of(QUIET).em(0.9));
        if !items.is_empty() {
            p.words([MARGIN, y], [INSIDE, 2.0], format!("{} of {}", at + 1, items.len()), How::of(QUIET).em(0.9).at(Side::Right));
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &'static str, is: Is) -> Item {
        Item { key, label: key, about: format!("about {key}"), when: None, is }
    }

    fn one(key: &'static str, n: usize) -> Item {
        item(key, Is::One { of: (0..n).map(|i| format!("{key}{i}")).collect(), at: 0 })
    }

    fn menu() -> Menu {
        let keys = vec![item("Jump", Is::Key("Space".into())), item("back", Is::Does), item("set", Is::Fixed { value: "on".into(), by: "VICTORY_SET" })];
        let many: Vec<Item> = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p"].into_iter().map(|k| one(k, 3)).collect();
        Menu::new(vec![Leaf { name: "Picture", items: many }, Leaf { name: "Keys", items: keys }])
    }

    #[test]
    fn a_value_counts_once_it_stands_or_the_player_goes_on() {
        let (mut m, t) = (menu(), Instant::now());
        let later = |ms| t + Duration::from_millis(ms);
        assert_eq!(m.act(Do::Right, t), []);
        assert_eq!(m.act(Do::Right, later(200)), []);
        assert!(m.changed.is_some() && m.page().text().contains(&"a2"));
        assert_eq!(m.due(later(400)), None, "not that long since the last key");
        assert_eq!(m.due(later(700)), Some(Act::Set { key: "a", to: 2 }));
        assert_eq!((m.due(later(9000)), m.changed.is_some()), (None, false));
        // Round and round; and whoever goes on has made up their mind.
        assert_eq!(m.act(Do::Right, later(1000)), []);
        assert_eq!(m.act(Do::Left, later(1100)), []);
        assert_eq!(m.act(Do::Down, later(1200)), [Act::Set { key: "a", to: 2 }]);
        assert_eq!(m.act(Do::Left, later(1300)), []);
        assert_eq!(m.act(Do::Back, later(1400)), [Act::Set { key: "b", to: 2 }, Act::Close]);
        assert_eq!(m.act(Do::LeafAfter, later(1500)), []);
    }

    #[test]
    fn the_page_moves_along_with_the_player() {
        let (mut m, t) = (menu(), Instant::now());
        let seen = |m: &Menu| m.page().text().iter().filter(|t| t.len() == 1 && t.is_ascii()).map(ToString::to_string).collect::<String>();
        assert_eq!(seen(&m), "abcdefghijklmn");
        for _ in 0..14 {
            m.act(Do::Down, t);
        }
        assert_eq!((seen(&m).as_str(), m.item().unwrap().key), ("bcdefghijklmno", "o"));
        m.act(Do::Down, t);
        m.act(Do::Down, t);
        assert_eq!((seen(&m).as_str(), m.item().unwrap().key), ("abcdefghijklmn", "a"), "the first follows the last");
        m.act(Do::Up, t);
        assert_eq!((seen(&m).as_str(), m.item().unwrap().key), ("cdefghijklmnop", "p"));
        assert!(m.page().text().contains(&"16 of 16"));
        // Fewer of them: nobody stands beside the page.
        let mut fewer = menu().leaves;
        fewer[0].items.truncate(3);
        m.renew(fewer);
        assert_eq!(m.item().unwrap().key, "c");
        m.renew(Vec::new());
        assert!(m.item().is_none() && m.act(Do::Down, t).is_empty() && m.act(Do::Right, t).is_empty());
        m.page();
    }

    #[test]
    fn a_control_gets_the_next_key() {
        let (mut m, t) = (menu(), Instant::now());
        m.act(Do::LeafAfter, t);
        assert_eq!(m.act(Do::Right, t), [], "only Enter begins that");
        assert_eq!(m.act(Do::Enter, t), [Act::Listen(true)]);
        assert!(m.listens() && m.page().text().contains(&"press a key or a mouse button"));
        assert_eq!(m.heard(b'E'), [Act::Listen(false), Act::Bind { key: "Jump", to: Some(b'E') }]);
        assert!(!m.listens());
        m.act(Do::Enter, t);
        assert_eq!(m.heard(DELETE), [Act::Listen(false), Act::Bind { key: "Jump", to: None }]);
        m.act(Do::Enter, t);
        assert_eq!(m.heard(ESCAPE), [Act::Listen(false)]);
        m.act(Do::Down, t);
        assert_eq!(m.act(Do::Enter, t), [Act::Told("back")]);
        // What the environment says stays.
        m.act(Do::Down, t);
        assert_eq!(m.act(Do::Right, t), []);
        assert!(m.changed.is_none() && m.page().text().iter().any(|t| t.contains("VICTORY_SET")));
        // The one that does something is told by Enter alone, and the last page is followed by the first.
        m.act(Do::Up, t);
        assert_eq!(m.act(Do::Left, t), []);
        m.act(Do::LeafAfter, t);
        assert_eq!(m.item().unwrap().key, "a");
    }

    #[test]
    fn what_went_wrong_is_said_until_the_next_key() {
        let (mut m, t) = (menu(), Instant::now());
        m.leaves[0].items[0].when = Some("from the next start on");
        assert!(m.page().text().contains(&"from the next start on"));
        m.went("a", Err("the disk is full".into()));
        let page = m.page();
        assert!(page.text().contains(&"a: the disk is full") && !page.text().contains(&"from the next start on"));
        m.act(Do::Down, t);
        assert!(!m.page().text().contains(&"a: the disk is full"));
        // It went well: that is said where the player is, not of what they have left.
        m.went("a", Ok(()));
        assert!(m.said.is_none());
        m.went("b", Ok(()));
        assert!(m.page().text().contains(&"Kept."));
        m.act(Do::Up, t);
        m.went("a", Ok(()));
        assert!(m.page().text().contains(&"Kept. from the next start on"));
    }
}
