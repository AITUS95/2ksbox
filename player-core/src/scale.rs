//! The scales View > Scale holds the picture at: each whole one from 1x
//! and two steps after it, in the screen's real pixels per scanline
//! (doc 03, "Geometry").

/// What follows each whole scale, in hundredths (user, 2027-01-02).
const STEPS: [u32; 3] = [0, 35, 65];

/// A held scale, in hundredths: 135 is 1.35x.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale(u32);

impl Scale {
    /// Every scale the menu lists: 1x to `most`x, each with its steps,
    /// which its key goes through.
    pub fn list(most: u32) -> impl Iterator<Item = Scale> {
        (1..=most.max(1)).flat_map(|n| STEPS.map(|step| Scale(n * 100 + step)))
    }

    /// Where Ctrl+Alt+`n` goes from the scale held now: to `n`x, then
    /// through its steps and back (2x, 2.35x, 2.65x, 2x).
    pub fn key(n: u32, held: Option<Scale>) -> Scale {
        let next = held
            .filter(|s| s.0 / 100 == n)
            .and_then(|s| STEPS.into_iter().find(|&step| step > s.0 % 100));
        Scale(n * 100 + next.unwrap_or(0))
    }

    pub fn factor(self) -> f32 {
        self.0 as f32 / 100.0
    }

    /// "2x", "2.35x", "2.65x".
    pub fn label(self) -> String {
        match self.0 % 100 {
            0 => format!("{}x", self.0 / 100),
            step => format!("{}.{step:02}x", self.0 / 100),
        }
    }
}
