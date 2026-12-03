#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub quoted: bool,
    pub wildcard: bool,
    pub brace_list: bool,
    pub operator: bool,
    bare: Vec<bool>,
}

const OPERATORS: &[&str] = &[
    "<<<", "&>>", "&&", "||", ";;", ">>", ">&", ">|", "&>", "<<", "<&", "<>", ";", "|", "&", "<",
    ">", "(", ")", "\n", "\r",
];

pub fn read(cmd: &str) -> Vec<Token> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut word = Word::default();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => match chars.get(i + 1) {
                Some('\n') => i += 2,
                Some(&next) => {
                    word.push(next, false);
                    word.quoted = true;
                    i += 2;
                }
                None => {
                    word.push('\\', false);
                    word.quoted = true;
                    i += 1;
                }
            },
            '\'' => {
                word.quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i], false);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                word.quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' {
                        match chars.get(i + 1) {
                            Some('\n') => {
                                i += 2;
                                continue;
                            }
                            Some(&next @ ('$' | '`' | '"' | '\\')) => {
                                word.push(next, false);
                                i += 2;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    word.push(chars[i], false);
                    i += 1;
                }
                i += 1;
            }
            c if OPERATORS.iter().any(|op| op.starts_with(c)) => {
                word.finish(&mut out);
                let rest: String = chars[i..].iter().take(3).collect();
                let op = OPERATORS
                    .iter()
                    .find(|op| rest.starts_with(**op))
                    .copied()
                    .unwrap_or("");
                out.push(Token {
                    text: op.to_string(),
                    quoted: false,
                    wildcard: false,
                    brace_list: false,
                    operator: true,
                    bare: vec![true; op.chars().count()],
                });
                i += op.chars().count().max(1);
            }
            c if c.is_whitespace() => {
                word.finish(&mut out);
                i += 1;
            }
            c => {
                word.push(c, true);
                i += 1;
            }
        }
    }
    word.finish(&mut out);
    out
}

pub fn segments(tokens: &[Token]) -> impl Iterator<Item = &[Token]> {
    tokens
        .split(|t| t.operator)
        .filter(|segment| !segment.is_empty())
}

impl Token {
    pub fn is_assignment(&self) -> bool {
        if self.operator {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let Some(eq) = chars.iter().position(|c| *c == '=') else {
            return false;
        };
        eq > 0
            && self.bare[..=eq].iter().all(|b| *b)
            && chars[..eq].iter().all(|c| c.is_alphanumeric() || *c == '_')
    }

    pub fn basename(&self) -> Token {
        let name = crate::path::basename(&self.text);
        let len = name.chars().count();
        let bare = self.bare[self.bare.len() - len..].to_vec();
        let mut token = Token {
            text: name.to_string(),
            quoted: self.quoted,
            wildcard: false,
            brace_list: false,
            operator: self.operator,
            bare,
        };
        token.classify();
        token
    }

    pub fn matches(&self, word: &str) -> bool {
        self.matches_folded(word, false)
    }

    pub fn matches_folded(&self, word: &str, fold: bool) -> bool {
        let pattern = self.pattern(fold);
        let word: Vec<char> = word
            .chars()
            .map(|c| if fold { c.to_ascii_lowercase() } else { c })
            .collect();
        let mut row = vec![false; word.len() + 1];
        row[0] = true;
        for part in &pattern {
            let mut next = vec![false; word.len() + 1];
            for j in 0..=word.len() {
                next[j] = match part {
                    Part::Any => row[j] || (j > 0 && next[j - 1]),
                    Part::One => j > 0 && row[j - 1],
                    Part::Char(c) => j > 0 && row[j - 1] && word[j - 1] == *c,
                };
            }
            row = next;
        }
        row[word.len()]
    }

    fn pattern(&self, fold: bool) -> Vec<Part> {
        let chars: Vec<char> = self.text.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if self.bare[i] {
                match c {
                    '*' => {
                        out.push(Part::Any);
                        i += 1;
                        continue;
                    }
                    '?' => {
                        out.push(Part::One);
                        i += 1;
                        continue;
                    }
                    '[' => {
                        if let Some(close) = self.bracket_end(&chars, i) {
                            out.push(Part::One);
                            i = close + 1;
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            out.push(Part::Char(if fold { c.to_ascii_lowercase() } else { c }));
            i += 1;
        }
        out
    }

    fn bracket_end(&self, chars: &[char], open: usize) -> Option<usize> {
        let mut first = open + 1;
        if matches!(chars.get(first), Some('!' | '^')) {
            first += 1;
        }
        if chars.get(first) == Some(&']') {
            first += 1;
        }
        (first..chars.len()).find(|&j| chars[j] == ']' && self.bare[j])
    }

    fn classify(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        self.wildcard = (0..chars.len()).any(|i| {
            self.bare[i]
                && match chars[i] {
                    '*' | '?' => true,
                    '[' => self.bracket_end(&chars, i).is_some(),
                    _ => false,
                }
        });
        let mut open: Vec<(bool, bool)> = Vec::new();
        let mut list = false;
        for i in 0..chars.len() {
            if !self.bare[i] {
                continue;
            }
            match chars[i] {
                '{' => open.push((false, false)),
                ',' => {
                    if let Some(frame) = open.last_mut() {
                        frame.0 = true;
                    }
                }
                '.' if i + 1 < chars.len() && chars[i + 1] == '.' && self.bare[i + 1] => {
                    if let Some(frame) = open.last_mut() {
                        frame.1 = true;
                    }
                }
                '}' => {
                    if let Some((comma, dots)) = open.pop() {
                        list |= comma || dots;
                    }
                }
                _ => {}
            }
        }
        self.brace_list = list;
    }
}

enum Part {
    Any,
    One,
    Char(char),
}

#[derive(Default)]
struct Word {
    text: String,
    bare: Vec<bool>,
    quoted: bool,
}

impl Word {
    fn push(&mut self, c: char, bare: bool) {
        self.text.push(c);
        self.bare.push(bare);
    }

    fn finish(&mut self, out: &mut Vec<Token>) {
        if self.text.is_empty() && !self.quoted {
            return;
        }
        let word = std::mem::take(self);
        let mut token = Token {
            text: word.text,
            quoted: word.quoted,
            wildcard: false,
            brace_list: false,
            operator: false,
            bare: word.bare,
        };
        token.classify();
        out.push(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(cmd: &str) -> Vec<String> {
        read(cmd).into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn quoting_follows_posix_for_backslash_single_and_double_quotes() {
        assert_eq!(texts(r"c\url x"), ["curl", "x"]);
        assert_eq!(texts(r"a\ b c"), ["a b", "c"]);
        assert_eq!(texts(r"'a\b' c"), [r"a\b", "c"]);
        assert_eq!(texts(r#""a\$b\`c\"d\\e\f""#), [r#"a$b`c"d\e\f"#]);
        assert_eq!(texts("cu\\\nrl x"), ["curl", "x"]);
        assert_eq!(texts("\"a\\\nb\""), ["ab"]);
        assert_eq!(texts("'' x"), ["", "x"]);
        assert_eq!(texts(r#"c"ur"l 'it''s'"#), ["curl", "its"]);
        assert_eq!(
            texts("a;b|c&&d>e"),
            ["a", ";", "b", "|", "c", "&&", "d", ">", "e"]
        );
        assert_eq!(texts("a '>' b"), ["a", ">", "b"]);
        assert!(!read("a '>' b")[1].operator);
        assert_eq!(texts(r"trailing\"), [r"trailing\"]);

        let quoted: Vec<bool> = read(r#"plain c\url 'x' "y" z"w""#)
            .iter()
            .map(|t| t.quoted)
            .collect();
        assert_eq!(quoted, [false, true, true, true, true]);

        let wild: Vec<bool> = read(r"*.rs a? [ab] [ '*' \? x[1 [[ ab]")
            .iter()
            .map(|t| t.wildcard)
            .collect();
        assert_eq!(
            wild,
            [true, true, true, false, false, false, false, false, false]
        );

        let braces: Vec<bool> = read(r"{a,b} x{1..3} {} {a} '{a,b}' \{a,b} {a\,b} {x,{y}}")
            .iter()
            .map(|t| t.brace_list)
            .collect();
        assert_eq!(
            braces,
            [true, true, false, false, false, false, false, true]
        );
    }

    #[test]
    fn a_wildcard_matches_the_words_the_shell_could_expand_it_to() {
        let token = |s: &str| read(s).remove(0);
        assert!(token("pus?").matches("push"));
        assert!(token("p*").matches("push"));
        assert!(token("*").matches("push"));
        assert!(token("p[uv]sh").matches("push"));
        assert!(token("p[]]sh").matches("p]sh"));
        assert!(!token("*.rs").matches("push"));
        assert!(!token("pu'?'h").matches("push"));
        assert!(token("CUR?").matches_folded("curl", true));
        assert!(!token("cur?").matches("curly"));
    }

    #[test]
    fn assignments_need_an_unquoted_name() {
        let first = |s: &str| read(s).remove(0).is_assignment();
        assert!(first("FOO=1 x"));
        assert!(first("FOO=\"a b\" x"));
        assert!(!first("\"FOO\"=1 x"));
        assert!(!first(r"FOO\=1 x"));
        assert!(!first("=1 x"));
        assert!(!first("a-b=1 x"));
    }
}
