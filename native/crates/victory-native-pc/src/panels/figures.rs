//! How the game runs, in a corner of the picture: how long its frames take, and what they cost the PC.
use super::page::*;

/// The numbers. Whatever is not known has no line.
#[derive(Clone, Default, Debug)]
pub(super) struct Figures {
    /// How long a frame took on average in the last second (milliseconds, as all of them here).
    pub(super) frame: Option<f32>,
    /// So many frames the screen gets for one of the engine's, where the card generates some between them.
    pub(super) shown: Option<f32>,
    /// ... on average the slowest hundredth of the frames of the last minute, the slowest thousandth, and the longest.
    pub(super) slow: Option<[f32; 3]>,
    /// The last frames, one after the other.
    pub(super) last: Vec<f32>,
    /// How busy the graphics card is (percent), and its memory: what the game has of it, and what it may have.
    pub(super) card: Option<f32>,
    pub(super) card_memory: Option<[u64; 2]>,
    /// How busy the processor is: with the game, with everything.
    pub(super) processor: Option<[f32; 2]>,
    /// Ordinary memory: what the game has, and what is free.
    pub(super) memory: Option<[u64; 2]>,
    /// Pipelines that are being made.
    pub(super) waiting: u64,
}

/// Columns of the graph.
const COLUMNS: usize = 200;

impl Figures {
    /// What the times of the last minute's frames say, the oldest first.
    pub(super) fn of_frames(times: &[f32]) -> Figures {
        let mut second = 0.0;
        let recent = times.iter().rev().take_while(|&&t| {
            let within = second < 1000.0;
            second += t;
            within
        });
        let recent: Vec<_> = recent.copied().collect();
        let mean = |of: &[f32]| of.iter().sum::<f32>() / of.len() as f32;
        let mut sorted = times.to_vec();
        sorted.sort_by(|a, b| b.total_cmp(a));
        let slowest = |part: usize| mean(&sorted[..sorted.len().div_ceil(part)]);
        Figures {
            frame: (!recent.is_empty()).then(|| mean(&recent)),
            slow: (!sorted.is_empty()).then(|| [slowest(100), slowest(1000), sorted[0]]),
            last: times[times.len().saturating_sub(COLUMNS)..].to_vec(),
            ..Figures::default()
        }
    }

    /// Frames a second on the screen, and how many of them are generated.
    fn with_generated(&self) -> Option<[f32; 2]> {
        let real = 1000.0 / self.frame.filter(|&ms| ms > 0.0)?;
        let shown = real * self.shown?;
        Some([shown, (shown - real).max(0.0)])
    }

    /// The panel: all of it, or only how fast the game runs.
    pub(super) fn page(&self, all: bool) -> Page {
        if all { self.whole() } else { self.short() }
    }

    fn short(&self) -> Page {
        let mut p = Page::wide(15.5);
        let y = p.more(2.2);
        p.words([0.8, y], [4.6, 2.2], rate(self.frame), How::of(TEXT).em(1.35).bold());
        p.words([5.2, y], [4.4, 2.2], time(self.frame), How::of(QUIET).at(Side::Right));
        p.words([9.8, y], [4.9, 2.2], format!("1% {}", rate(self.slow.map(|s| s[0]))), How::of(VALUE).at(Side::Right));
        if let Some([shown, generated]) = self.with_generated() {
            let y = p.more(1.6);
            p.words([0.8, y], [7.4, 1.4], format!("{shown:.0} fps shown"), How::of(VALUE));
            p.words([8.2, y], [6.5, 1.4], format!("{generated:.0} generated"), How::of(QUIET).at(Side::Right));
        }
        p
    }

    fn whole(&self) -> Page {
        const WIDTH: f32 = 19.0;
        const MARGIN: f32 = 0.9;
        const INSIDE: f32 = WIDTH - 2.0 * MARGIN;
        let mut p = Page::wide(WIDTH);
        p.more(0.35);
        let y = p.more(2.6);
        p.words([MARGIN, y], [INSIDE, 2.6], rate(self.frame), How::of(TEXT).em(1.9).bold());
        p.words([MARGIN, y], [INSIDE, 2.6], time(self.frame), How::of(QUIET).em(1.2).at(Side::Right));
        // The lines are sixty frames a second and thirty.
        let y = p.more(3.6);
        let numbers = [vec![0.0; COLUMNS - self.last.len().min(COLUMNS)], self.last.clone()].concat();
        p.fill([MARGIN, y], [INSIDE, 3.2], HEAD);
        p.marks.push(Mark::Columns { at: [MARGIN, y], size: [INSIDE, 3.2], numbers, top: 50.0, lines: vec![1000.0 / 60.0, 1000.0 / 30.0], colour: pace });
        let line = |p: &mut Page, what: &str, value: String, colour: Colour| {
            let y = p.more(1.45);
            p.words([MARGIN, y], [INSIDE, 1.45], what, How::of(QUIET));
            p.words([MARGIN, y], [INSIDE, 1.45], value, How::of(colour).at(Side::Right));
        };
        let bar = |p: &mut Page, part: f32, colour: Colour| {
            let y = p.more(0.55);
            p.fill([MARGIN, y], [INSIDE, 0.25], LINE);
            p.fill([MARGIN, y], [INSIDE * part.clamp(0.0, 1.0), 0.25], colour);
        };
        if let Some([shown, generated]) = self.with_generated() {
            line(&mut p, "on the screen", format!("{shown:.0} fps"), TEXT);
            line(&mut p, "of them generated", format!("{generated:.0} fps"), TEXT);
        }
        if let Some([hundredth, thousandth, longest]) = self.slow {
            for (what, t) in [("slowest 1%", hundredth), ("slowest 0.1%", thousandth), ("longest in a minute", longest)] {
                line(&mut p, what, format!("{}   {}", rate(Some(t)), time(Some(t))), pace(t));
            }
        }
        if self.card.is_some() || self.card_memory.is_some() {
            p.more(0.35);
            p.rule(MARGIN);
            p.more(0.25);
        }
        if let Some(busy) = self.card {
            line(&mut p, "graphics card", format!("{busy:.0}%"), TEXT);
            bar(&mut p, busy / 100.0, ACCENT);
        }
        if let Some([has, may]) = self.card_memory {
            // (Beyond what Windows gives the game, the card's memory is swapped, and frames stop for it.)
            let part = has as f32 / may.max(1) as f32;
            line(&mut p, "its memory", format!("{} of {}", gigabytes(has), gigabytes(may)), full(part));
            bar(&mut p, part, full(part));
        }
        if self.processor.is_some() || self.memory.is_some() {
            p.more(0.35);
            p.rule(MARGIN);
            p.more(0.25);
        }
        if let Some([game, everything]) = self.processor {
            line(&mut p, "processor", format!("game {game:.0}%   all {everything:.0}%"), TEXT);
        }
        if let Some([has, free]) = self.memory {
            line(&mut p, "memory", format!("game {}   free {}", gigabytes(has), gigabytes(free)), if free < 1 << 30 { WARN } else { TEXT });
        }
        if self.waiting > 0 {
            line(&mut p, "pipelines being made", self.waiting.to_string(), WARN);
        }
        p.more(0.6);
        p
    }
}

fn rate(ms: Option<f32>) -> String {
    ms.filter(|&ms| ms > 0.0).map_or("- fps".into(), |ms| format!("{:.0} fps", 1000.0 / ms))
}

fn time(ms: Option<f32>) -> String {
    ms.map_or("- ms".into(), |ms| format!("{ms:.1} ms"))
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / f64::from(1 << 30))
}

/// (A little more than a sixtieth and a thirtieth of a second: a limit of so many frames is not held to the microsecond.)
fn pace(ms: f32) -> Colour {
    match ms {
        ..=17.5 => GOOD,
        ..=34.5 => WARN,
        _ => BAD,
    }
}

fn full(part: f32) -> Colour {
    match part {
        ..=0.9 => TEXT,
        ..=1.0 => WARN,
        _ => BAD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_second_and_the_slowest_frames_of_a_minute() {
        // A minute of sixty a second, of which three frames are late, then a second of a hundred.
        let mut times = vec![1000.0 / 60.0; 3600];
        (times[7], times[900], times[1800]) = (300.0, 60.0, 90.0);
        times.extend([10.0; 100]);
        let f = Figures::of_frames(&times);
        assert_eq!(f.frame, Some(10.0));
        let [hundredth, thousandth, longest] = f.slow.unwrap();
        // Thirty-seven of 3700, and four.
        let usual = 1000.0 / 60.0;
        assert!((hundredth - (450.0 + 34.0 * usual) / 37.0).abs() < 1e-2, "{hundredth}");
        assert!((thousandth - (450.0 + usual) / 4.0).abs() < 1e-2, "{thousandth}");
        assert_eq!((longest, f.last.len()), (300.0, COLUMNS));
        // One frame longer than a second is the last second's; and before the first there is nothing.
        assert_eq!(Figures::of_frames(&[5.0, 2000.0]).frame, Some(2000.0));
        let none = Figures::of_frames(&[]);
        assert!(none.frame.is_none() && none.slow.is_none() && none.last.is_empty());
    }

    #[test]
    fn generated_frames_are_counted_beside_the_engines() {
        let mut f = Figures::of_frames(&[25.0; 100]);
        assert_eq!(f.with_generated(), None);
        f.shown = Some(3.0);
        assert_eq!(f.page(false).text(), ["40 fps", "25.0 ms", "1% 40 fps", "120 fps shown", "80 generated"]);
        let all = f.page(true).text().join("|");
        assert!(all.starts_with("40 fps|") && all.contains("on the screen|120 fps|of them generated|80 fps"), "{all}");
        // The driver may show fewer than there are.
        f.shown = Some(0.5);
        assert_eq!(f.with_generated(), Some([20.0, 0.0]));
    }

    #[test]
    fn only_what_is_known_has_a_line() {
        let mut f = Figures::of_frames(&[20.0; 100]);
        let short = f.page(false);
        assert_eq!(short.text(), ["50 fps", "20.0 ms", "1% 50 fps"]);
        let few = f.page(true);
        assert!(!few.text().iter().any(|t| t.contains("card") || t.contains("memory")), "{:?}", few.text());
        f.card = Some(97.4);
        f.card_memory = Some([11 << 30, 10 << 30]);
        f.processor = Some([41.6, 55.0]);
        f.memory = Some([13 << 30, 512 << 20]);
        f.waiting = 12;
        let all = f.page(true);
        for said in ["97%", "11.0 GB of 10.0 GB", "game 42%   all 55%", "game 13.0 GB   free 0.5 GB", "12"] {
            assert!(all.text().contains(&said), "{said}: {:?}", all.text());
        }
        assert!(all.size[1] > few.size[1]);
        let colour = |of: &str| all.marks.iter().find_map(|m| if let Mark::Words { text, how, .. } = m { (text == of).then_some(how.colour) } else { None });
        assert_eq!((colour("11.0 GB of 10.0 GB"), colour("game 13.0 GB   free 0.5 GB")), (Some(BAD), Some(WARN)));
        // Without a frame there are no numbers, and nothing is divided by nought.
        assert_eq!(Figures::default().page(false).text(), ["- fps", "- ms", "1% - fps"]);
        Figures::default().page(true);
    }
}
