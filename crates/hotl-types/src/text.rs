pub fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn tail_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

pub fn ellipsize(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s.to_string(),
    }
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn elapsed(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_bytes_keeps_whole_characters_within_the_byte_cap() {
        for (text, max, want) in [
            ("", 0, ""),
            ("abc", 0, ""),
            ("abc", 2, "ab"),
            ("abc", 3, "abc"),
            ("abc", 9, "abc"),
            ("héllo", 2, "h"),
            ("héllo", 3, "hé"),
            ("日本語", 4, "日"),
            ("日本語", 6, "日本"),
            ("🦀🦀", 7, "🦀"),
            ("ab🦀cd", 5, "ab"),
        ] {
            assert_eq!(clip_bytes(text, max), want, "{text:?} at {max}");
        }
    }

    #[test]
    fn tail_bytes_keeps_whole_characters_within_the_byte_cap_from_the_end() {
        for (text, max, want) in [
            ("", 0, ""),
            ("abc", 0, ""),
            ("abc", 2, "bc"),
            ("abc", 3, "abc"),
            ("abc", 9, "abc"),
            ("héllo", 4, "llo"),
            ("héllo", 5, "éllo"),
            ("日本語", 4, "語"),
            ("日本語", 6, "本語"),
            ("🦀🦀", 7, "🦀"),
            ("ab🦀cd", 5, "cd"),
        ] {
            assert_eq!(tail_bytes(text, max), want, "{text:?} at {max}");
        }
    }

    #[test]
    fn ellipsize_counts_characters_and_marks_a_cut() {
        for (text, max, want) in [
            ("", 0, ""),
            ("abc", 0, "…"),
            ("abc", 2, "ab…"),
            ("abc", 3, "abc"),
            ("abc", 9, "abc"),
            ("héllo", 2, "hé…"),
            ("日本語", 1, "日…"),
            ("🦀🦀🦀", 2, "🦀🦀…"),
        ] {
            assert_eq!(ellipsize(text, max), want, "{text:?} at {max}");
        }
    }

    #[test]
    fn human_bytes_uses_one_decimal_above_a_kilobyte() {
        for (n, want) in [
            (0, "0 B"),
            (512, "512 B"),
            (1023, "1023 B"),
            (1024, "1.0 KB"),
            (1536, "1.5 KB"),
            (1_048_575, "1024.0 KB"),
            (1_048_576, "1.0 MB"),
            (5_500_000, "5.2 MB"),
            (1_073_741_824, "1.0 GB"),
            (3 * 1024 * 1024 * 1024, "3.0 GB"),
        ] {
            assert_eq!(human_bytes(n), want, "{n}");
        }
    }

    #[test]
    fn elapsed_reads_seconds_then_minutes_then_hours() {
        for (secs, want) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m 0s"),
            (65, "1m 5s"),
            (3599, "59m 59s"),
            (3600, "1h 00m"),
            (3720, "1h 02m"),
            (86_400, "24h 00m"),
        ] {
            assert_eq!(elapsed(secs), want, "{secs}");
        }
    }
}
