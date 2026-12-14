const MAX_REGEX_GROUPS: usize = 64;
const MAX_REGEX_DEPTH: usize = 64;
const MAX_REGEX_REPEAT: usize = 256;

#[derive(Debug, Clone)]
pub(super) enum RegexClassItem {
    Char(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

impl RegexClassItem {
    pub(super) fn matches(&self, ch: char) -> bool {
        match *self {
            Self::Char(c) => ch == c,
            Self::Range(lo, hi) => (lo..=hi).contains(&ch),
            Self::Digit(pos) => ch.is_ascii_digit() == pos,
            Self::Word(pos) => is_regex_word_char(ch) == pos,
            Self::Space(pos) => is_regex_space_char(ch) == pos,
        }
    }
}

pub(super) fn is_regex_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_regex_space_char(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') || ch.is_whitespace()
}

#[derive(Debug, Clone)]
pub(super) enum RegexAst {
    Empty,
    Char(char),
    Any,
    Class {
        negated: bool,
        items: Vec<RegexClassItem>,
    },
    AnchorStart,
    AnchorEnd,
    WordBoundary {
        negated: bool,
    },
    Seq(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Repeat {
        inner: Box<RegexAst>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
    Group {
        index: Option<usize>,
        inner: Box<RegexAst>,
    },
}

pub(super) struct RegexParser<'a> {
    chars: &'a [char],
    pos: usize,
    num_groups: usize,
}

impl<'a> RegexParser<'a> {
    pub(super) fn parse(pattern: &str) -> Option<(RegexAst, usize)> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut parser = RegexParser {
            chars: &chars,
            pos: 0,
            num_groups: 0,
        };
        let ast = parser.parse_alt(0)?;
        if parser.pos != parser.chars.len() {
            return None;
        }
        Some((ast, parser.num_groups))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_alt(&mut self, depth: usize) -> Option<RegexAst> {
        if depth > MAX_REGEX_DEPTH {
            return None;
        }
        let mut branches = vec![self.parse_seq(depth + 1)?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_seq(depth + 1)?);
        }
        if branches.len() == 1 {
            branches.pop()
        } else {
            Some(RegexAst::Alt(branches))
        }
    }

    fn parse_seq(&mut self, depth: usize) -> Option<RegexAst> {
        if depth > MAX_REGEX_DEPTH {
            return None;
        }
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, '|' | ')') {
                break;
            }
            let atom = self.parse_atom(depth + 1)?;
            let node = self.parse_quantifier(atom)?;
            items.push(node);
        }
        match items.len() {
            0 => Some(RegexAst::Empty),
            1 => items.pop(),
            _ => Some(RegexAst::Seq(items)),
        }
    }

    fn parse_atom(&mut self, depth: usize) -> Option<RegexAst> {
        let ch = self.peek()?;
        match ch {
            '*' | '+' | '?' => None,
            '^' => {
                self.pos += 1;
                Some(RegexAst::AnchorStart)
            }
            '$' => {
                self.pos += 1;
                Some(RegexAst::AnchorEnd)
            }
            '.' => {
                self.pos += 1;
                Some(RegexAst::Any)
            }
            '(' => {
                self.pos += 1;
                let group_index = if self.chars.get(self.pos) == Some(&'?')
                    && self.chars.get(self.pos + 1) == Some(&':')
                {
                    self.pos += 2;
                    None
                } else {
                    if self.num_groups >= MAX_REGEX_GROUPS {
                        return None;
                    }
                    self.num_groups += 1;
                    Some(self.num_groups)
                };
                let inner = self.parse_alt(depth + 1)?;
                if self.peek() != Some(')') {
                    return None;
                }
                self.pos += 1;
                Some(RegexAst::Group {
                    index: group_index,
                    inner: Box::new(inner),
                })
            }
            '[' => self.parse_class(),
            '\\' => self.parse_escape_atom(),
            other => {
                self.pos += 1;
                Some(RegexAst::Char(other))
            }
        }
    }

    fn parse_escape_atom(&mut self) -> Option<RegexAst> {
        self.pos += 1; // consume '\\'
        let esc = self.peek()?;
        self.pos += 1;
        match esc {
            'd' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Digit(true)],
            }),
            'D' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Digit(false)],
            }),
            'w' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Word(true)],
            }),
            'W' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Word(false)],
            }),
            's' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Space(true)],
            }),
            'S' => Some(RegexAst::Class {
                negated: false,
                items: vec![RegexClassItem::Space(false)],
            }),
            'b' => Some(RegexAst::WordBoundary { negated: false }),
            'B' => Some(RegexAst::WordBoundary { negated: true }),
            _ => Some(RegexAst::Char(self.decode_escaped_char(esc))),
        }
    }

    fn decode_escaped_char(&mut self, esc: char) -> char {
        match esc {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'f' => '\x0c',
            'v' => '\x0b',
            '0' => '\0',
            'x' => self.parse_hex_char(2).unwrap_or('x'),
            'u' => self.parse_hex_char(4).unwrap_or('u'),
            other => other,
        }
    }

    fn parse_hex_char(&mut self, digits: usize) -> Option<char> {
        let slice = self.chars.get(self.pos..self.pos + digits)?;
        let mut val = 0u32;
        for &c in slice {
            val = (val << 4) | c.to_digit(16)?;
        }
        let ch = char::from_u32(val)?;
        self.pos += digits;
        Some(ch)
    }

    fn parse_class(&mut self) -> Option<RegexAst> {
        self.pos += 1; // consume '['
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        // ECMAScript / C++ `std::regex` grammar: an immediate `]` closes the class, so
        // `[]` matches nothing and `[^]` matches any character including `\n` (used by
        // real WOLF 3.5+ games such as `Aya no Homepage` `img=([^].*) `, #49).
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ']' {
                self.pos += 1;
                return Some(RegexAst::Class { negated, items });
            }
            let start = self.parse_class_atom()?;
            if let ClassAtom::Single(start_ch) = start
                && self.peek() == Some('-')
                && self
                    .chars
                    .get(self.pos + 1)
                    .is_some_and(|&next| next != ']')
            {
                self.pos += 1; // consume '-'
                let end = self.parse_class_atom()?;
                match end {
                    ClassAtom::Single(end_ch) => {
                        if start_ch > end_ch {
                            return None;
                        }
                        items.push(RegexClassItem::Range(start_ch, end_ch));
                    }
                    ClassAtom::Predefined(p) => {
                        items.push(RegexClassItem::Char(start_ch));
                        items.push(RegexClassItem::Char('-'));
                        items.push(p);
                    }
                }
            } else {
                items.push(match start {
                    ClassAtom::Single(c) => RegexClassItem::Char(c),
                    ClassAtom::Predefined(p) => p,
                });
            }
        }
        None
    }

    fn parse_class_atom(&mut self) -> Option<ClassAtom> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch != '\\' {
            return Some(ClassAtom::Single(ch));
        }
        let esc = self.peek()?;
        self.pos += 1;
        match esc {
            'd' => Some(ClassAtom::Predefined(RegexClassItem::Digit(true))),
            'D' => Some(ClassAtom::Predefined(RegexClassItem::Digit(false))),
            'w' => Some(ClassAtom::Predefined(RegexClassItem::Word(true))),
            'W' => Some(ClassAtom::Predefined(RegexClassItem::Word(false))),
            's' => Some(ClassAtom::Predefined(RegexClassItem::Space(true))),
            'S' => Some(ClassAtom::Predefined(RegexClassItem::Space(false))),
            other => Some(ClassAtom::Single(self.decode_escaped_char(other))),
        }
    }

    fn parse_quantifier(&mut self, atom: RegexAst) -> Option<RegexAst> {
        let Some(ch) = self.peek() else {
            return Some(atom);
        };
        let (min, max) = match ch {
            '*' => {
                self.pos += 1;
                (0, None)
            }
            '+' => {
                self.pos += 1;
                (1, None)
            }
            '?' => {
                self.pos += 1;
                (0, Some(1))
            }
            '{' => {
                let Some(bounds) = self.try_parse_brace_quantifier() else {
                    return Some(atom);
                };
                bounds
            }
            _ => return Some(atom),
        };
        if min > MAX_REGEX_REPEAT || max.is_some_and(|m| m > MAX_REGEX_REPEAT || m < min) {
            return None;
        }
        let greedy = if self.peek() == Some('?') {
            self.pos += 1;
            false
        } else {
            true
        };
        Some(RegexAst::Repeat {
            inner: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    fn try_parse_brace_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        let saved = self.pos;
        self.pos += 1; // consume '{'
        let min_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == min_start {
            self.pos = saved;
            return None;
        }
        let min_str: String = self.chars[min_start..self.pos].iter().collect();
        let Ok(min) = min_str.parse::<usize>() else {
            self.pos = saved;
            return None;
        };
        match self.peek() {
            Some('}') => {
                self.pos += 1;
                Some((min, Some(min)))
            }
            Some(',') => {
                self.pos += 1;
                if self.peek() == Some('}') {
                    self.pos += 1;
                    return Some((min, None));
                }
                let max_start = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
                if self.pos == max_start || self.peek() != Some('}') {
                    self.pos = saved;
                    return None;
                }
                let max_str: String = self.chars[max_start..self.pos].iter().collect();
                let Ok(max) = max_str.parse::<usize>() else {
                    self.pos = saved;
                    return None;
                };
                self.pos += 1; // consume '}'
                Some((min, Some(max)))
            }
            _ => {
                self.pos = saved;
                None
            }
        }
    }
}

enum ClassAtom {
    Single(char),
    Predefined(RegexClassItem),
}
