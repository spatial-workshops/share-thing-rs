use std::ops::Range;

use gtk::glib;
use sharething_core::{FoundLink, MessageFilter, Timestamp, find_links, ranges};

use crate::style::HIGHLIGHT;

/// The time of a message, with the date unless it is today.
pub fn time(time: Timestamp) -> String {
    let show = || {
        let time = glib::DateTime::from_unix_local(time.unix_seconds() as i64).ok()?;
        let now = glib::DateTime::now_local().ok()?;
        // Languages that count to 24 have no word for AM and PM.
        let uses_24_hours = time.format("%p").ok()?.is_empty();
        let clock = if uses_24_hours { "%H:%M" } else { "%-I:%M %p" };
        let is_today = time.ymd() == now.ymd();
        time.format(&if is_today { clock.to_owned() } else { format!("%b %-d, %Y at {clock}") }).ok()
    };
    show().map(String::from).unwrap_or_default()
}

pub fn size(bytes: i64) -> String {
    glib::format_size(bytes.max(0) as u64).into()
}

/// "1 match", "1,045 matches".
pub fn matches(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("{grouped} {}", if count == 1 { "match" } else { "matches" })
}

/// Pango markup that highlights every match of `query`.
pub fn highlighted(text: &str, query: &str) -> String {
    markup(text, query, &[])
}

/// The same, and makes web and email addresses clickable.
pub fn message(text: &str, query: &str) -> String {
    markup(text, query, &find_links(text))
}

fn markup(text: &str, query: &str, links: &[FoundLink]) -> String {
    let matches = ranges(query, text);
    // A match that starts in a link and ends outside it is highlighted in parts.
    let part = |part: Range<usize>| {
        let mut markup = String::new();
        let mut end = part.start;
        for found in matches.iter().filter(|found| found.start < part.end && found.end > part.start) {
            let found = found.start.max(part.start)..found.end.min(part.end);
            markup += &glib::markup_escape_text(&text[end..found.start]);
            // Black, to be readable on the highlight in dark mode too.
            markup += &format!(
                "<span background=\"{HIGHLIGHT}\" foreground=\"#000000\">{}</span>",
                glib::markup_escape_text(&text[found.clone()])
            );
            end = found.end;
        }
        markup + &glib::markup_escape_text(&text[end..part.end])
    };
    let mut markup = String::new();
    let mut end = 0;
    for link in links {
        markup += &part(end..link.range.start);
        markup += &format!("<a href=\"{}\">{}</a>", glib::markup_escape_text(&link.url), part(link.range.clone()));
        end = link.range.end;
    }
    markup + &part(end..text.len())
}

pub fn too_short_hint() -> String {
    format!("Type {} or more characters", MessageFilter::MINIMUM_TEXT_LENGTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_across_links() {
        assert_eq!(highlighted("a < b", ""), "a &lt; b");
        let span = |text| format!("<span background=\"#ff9900\" foreground=\"#000000\">{text}</span>");
        assert_eq!(highlighted("Été <été", "été"), format!("{} &lt;{}", span("Été"), span("été")));
        assert_eq!(
            message("see http://a.com/?b&c now", "SEE HTTP"),
            format!("{}<a href=\"http://a.com/?b&amp;c\">{}://a.com/?b&amp;c</a> now", span("see "), span("http"))
        );
    }

    #[test]
    fn counts_matches() {
        assert_eq!([0, 1, 1045, 1234567].map(matches), ["0 matches", "1 match", "1,045 matches", "1,234,567 matches"]);
    }
}
