//! Interface language, ITA / ENG. `tr!("italiano", "English")` picks a literal,
//! `trf!("{n} tracce", "{n} tracks")` formats. Set once at start and when the user switches.

use std::sync::atomic::{AtomicBool, Ordering};

static EN: AtomicBool = AtomicBool::new(true);

pub fn set_english(on: bool) {
    EN.store(on, Ordering::Relaxed);
}

pub fn english() -> bool {
    EN.load(Ordering::Relaxed)
}

/// `"it"` or `"en"`, for settings and the separation process' environment.
pub fn code() -> &'static str {
    if english() { "en" } else { "it" }
}

/// Environment variable that hands the language to the separation process.
pub const ENV: &str = "AZSTEM_LANG";

#[macro_export]
macro_rules! tr {
    ($it:literal, $en:literal) => {
        if $crate::i18n::english() { $en } else { $it }
    };
}

#[macro_export]
macro_rules! trf {
    ($it:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::i18n::english() { format!($en $(, $a)*) } else { format!($it $(, $a)*) }
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn picks_language() {
        let n = 3;
        super::set_english(false);
        assert_eq!(crate::trf!("{n} tracce", "{n} tracks"), "3 tracce");
        assert_eq!(crate::tr!("sì", "yes"), "sì");
        super::set_english(true);
        assert_eq!(crate::trf!("{n} tracce", "{n} tracks"), "3 tracks");
    }
}
