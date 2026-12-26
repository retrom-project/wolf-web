use super::regex_parse::{RegexAst, RegexClassItem, RegexParser, is_regex_word_char};
use super::{MAX_STRING_BYTES, WorldError};

// ---------------------------------------------------------------------------
// Pure-Rust, zero-dependency, bounded-step ECMAScript-subset regex engine
// for WOLF 3.x `op=122` (`0x40400`/`0x40500`/`0x40600`) & `op=112` (`op==6`).
// ---------------------------------------------------------------------------

const MAX_REGEX_STEPS: usize = 100_000;
const MAX_REGEX_INSTS: usize = 4_096;
const MAX_REGEX_STACK: usize = 4_096;

/// Result of a bounded-step WOLF regex match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WolfRegexMatch {
    pub(crate) start_char: usize,
    pub(crate) end_char: usize,
    pub(crate) start_byte: usize,
    pub(crate) end_byte: usize,
    /// Byte spans `(start, end)` for group 0 (whole match) and capture groups `1..=N`.
    groups: Vec<Option<(usize, usize)>>,
}

impl WolfRegexMatch {
    pub(crate) fn group<'a>(&self, haystack: &'a str, idx: usize) -> Option<&'a str> {
        self.groups
            .get(idx)
            .copied()
            .flatten()
            .and_then(|(s, e)| haystack.get(s..e))
    }
}

#[derive(Debug, Clone)]
enum RegexInst {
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
    Split(usize, usize),
    Jump(usize),
    SaveStart(usize),
    SaveEnd(usize),
    MarkLoop(usize),
    CheckProgress(usize),
    Match,
}

struct CompiledRegex {
    insts: Vec<RegexInst>,
    num_groups: usize,
    num_loops: usize,
}

struct RegexCompiler {
    insts: Vec<RegexInst>,
    num_loops: usize,
}

impl RegexCompiler {
    fn compile(pattern: &str) -> Option<CompiledRegex> {
        Self::compile_with_mode(pattern, false)
    }

    fn compile_full_match(pattern: &str) -> Option<CompiledRegex> {
        Self::compile_with_mode(pattern, true)
    }

    fn compile_with_mode(pattern: &str, full_match: bool) -> Option<CompiledRegex> {
        let (ast, num_groups) = RegexParser::parse(pattern)?;
        let mut compiler = Self {
            insts: Vec::new(),
            num_loops: 0,
        };
        compiler.emit(RegexInst::SaveStart(0))?;
        compiler.compile_node(&ast)?;
        if full_match {
            compiler.emit(RegexInst::AnchorEnd)?;
        }
        compiler.emit(RegexInst::SaveEnd(0))?;
        compiler.emit(RegexInst::Match)?;
        Some(CompiledRegex {
            insts: compiler.insts,
            num_groups,
            num_loops: compiler.num_loops,
        })
    }

    fn emit(&mut self, inst: RegexInst) -> Option<usize> {
        if self.insts.len() >= MAX_REGEX_INSTS {
            return None;
        }
        let pc = self.insts.len();
        self.insts.push(inst);
        Some(pc)
    }

    fn compile_node(&mut self, node: &RegexAst) -> Option<()> {
        match node {
            RegexAst::Empty => Some(()),
            RegexAst::Char(c) => {
                self.emit(RegexInst::Char(*c))?;
                Some(())
            }
            RegexAst::Any => {
                self.emit(RegexInst::Any)?;
                Some(())
            }
            RegexAst::Class { negated, items } => {
                self.emit(RegexInst::Class {
                    negated: *negated,
                    items: items.clone(),
                })?;
                Some(())
            }
            RegexAst::AnchorStart => {
                self.emit(RegexInst::AnchorStart)?;
                Some(())
            }
            RegexAst::AnchorEnd => {
                self.emit(RegexInst::AnchorEnd)?;
                Some(())
            }
            RegexAst::WordBoundary { negated } => {
                self.emit(RegexInst::WordBoundary { negated: *negated })?;
                Some(())
            }
            RegexAst::Seq(items) => {
                for item in items {
                    self.compile_node(item)?;
                }
                Some(())
            }
            RegexAst::Alt(branches) => {
                if branches.is_empty() {
                    return Some(());
                }
                let mut jump_patches = Vec::with_capacity(branches.len().saturating_sub(1));
                for (i, branch) in branches.iter().enumerate() {
                    let is_last = i + 1 == branches.len();
                    if is_last {
                        self.compile_node(branch)?;
                    } else {
                        let split_pc = self.emit(RegexInst::Split(0, 0))?;
                        let first_pc = self.insts.len();
                        self.compile_node(branch)?;
                        let jump_pc = self.emit(RegexInst::Jump(0))?;
                        let next_branch_pc = self.insts.len();
                        self.insts[split_pc] = RegexInst::Split(first_pc, next_branch_pc);
                        jump_patches.push(jump_pc);
                    }
                }
                let end_pc = self.insts.len();
                for jpc in jump_patches {
                    self.insts[jpc] = RegexInst::Jump(end_pc);
                }
                Some(())
            }
            RegexAst::Group { index, inner } => {
                if let Some(idx) = *index {
                    self.emit(RegexInst::SaveStart(idx))?;
                    self.compile_node(inner)?;
                    self.emit(RegexInst::SaveEnd(idx))?;
                } else {
                    self.compile_node(inner)?;
                }
                Some(())
            }
            RegexAst::Repeat {
                inner,
                min,
                max,
                greedy,
            } => {
                // Fast single-copy `e+` (`min == 1, max == None`) without duplicating `inner`.
                if *min == 1 && max.is_none() {
                    let slot = self.num_loops;
                    self.num_loops += 1;
                    let body_pc = self.emit(RegexInst::MarkLoop(slot))?;
                    self.compile_node(inner)?;
                    let split_pc = self.emit(RegexInst::Split(0, 0))?;
                    let rep_pc = self.emit(RegexInst::CheckProgress(slot))?;
                    self.emit(RegexInst::Jump(body_pc))?;
                    let after_pc = self.insts.len();
                    self.insts[split_pc] = if *greedy {
                        RegexInst::Split(rep_pc, after_pc)
                    } else {
                        RegexInst::Split(after_pc, rep_pc)
                    };
                    return Some(());
                }
                for _ in 0..*min {
                    self.compile_node(inner)?;
                }
                if let Some(m) = *max {
                    for _ in *min..m {
                        let split_pc = self.emit(RegexInst::Split(0, 0))?;
                        let body_pc = self.insts.len();
                        self.compile_node(inner)?;
                        let after_pc = self.insts.len();
                        self.insts[split_pc] = if *greedy {
                            RegexInst::Split(body_pc, after_pc)
                        } else {
                            RegexInst::Split(after_pc, body_pc)
                        };
                    }
                } else {
                    let slot = self.num_loops;
                    self.num_loops += 1;
                    let loop_pc = self.emit(RegexInst::Split(0, 0))?;
                    let body_pc = self.emit(RegexInst::MarkLoop(slot))?;
                    self.compile_node(inner)?;
                    self.emit(RegexInst::CheckProgress(slot))?;
                    self.emit(RegexInst::Jump(loop_pc))?;
                    let after_pc = self.insts.len();
                    self.insts[loop_pc] = if *greedy {
                        RegexInst::Split(body_pc, after_pc)
                    } else {
                        RegexInst::Split(after_pc, body_pc)
                    };
                }
                Some(())
            }
        }
    }
}

fn exec_regex_at(
    compiled: &CompiledRegex,
    chars: &[char],
    char_bytes: &[usize],
    start_pos: usize,
    steps: &mut usize,
) -> Option<WolfRegexMatch> {
    struct Frame {
        pc: usize,
        pos: usize,
        slots: Vec<Option<usize>>,
        loop_marks: Vec<Option<usize>>,
    }

    let mut stack: Vec<Frame> = Vec::with_capacity(16);
    let mut pc = 0usize;
    let mut pos = start_pos;
    let mut slots = vec![None; (compiled.num_groups + 1) * 2];
    let mut loop_marks = vec![None; compiled.num_loops];

    loop {
        *steps = steps.saturating_add(1);
        if *steps > MAX_REGEX_STEPS {
            return None;
        }
        let matched_step = match &compiled.insts[pc] {
            RegexInst::Char(expected) => {
                if chars.get(pos) == Some(expected) {
                    pos += 1;
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Any => {
                if let Some(&ch) = chars.get(pos)
                    && ch != '\n'
                    && ch != '\r'
                {
                    pos += 1;
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Class { negated, items } => {
                if let Some(&ch) = chars.get(pos) {
                    let hit = items.iter().any(|item| item.matches(ch));
                    if hit != *negated {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            RegexInst::AnchorStart => {
                if pos == 0 {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::AnchorEnd => {
                if pos == chars.len() {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::WordBoundary { negated } => {
                let left_word = pos > 0 && is_regex_word_char(chars[pos - 1]);
                let right_word = pos < chars.len() && is_regex_word_char(chars[pos]);
                let is_boundary = left_word != right_word;
                if is_boundary != *negated {
                    pc += 1;
                    true
                } else {
                    false
                }
            }
            RegexInst::Split(first, second) => {
                if stack.len() < MAX_REGEX_STACK {
                    stack.push(Frame {
                        pc: *second,
                        pos,
                        slots: slots.clone(),
                        loop_marks: loop_marks.clone(),
                    });
                }
                pc = *first;
                true
            }
            RegexInst::Jump(target) => {
                pc = *target;
                true
            }
            RegexInst::SaveStart(g) => {
                slots[g * 2] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::SaveEnd(g) => {
                slots[g * 2 + 1] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::MarkLoop(slot) => {
                loop_marks[*slot] = Some(pos);
                pc += 1;
                true
            }
            RegexInst::CheckProgress(slot) => {
                if loop_marks[*slot] == Some(pos) {
                    false
                } else {
                    pc += 1;
                    true
                }
            }
            RegexInst::Match => {
                let start_char = slots[0].unwrap_or(start_pos);
                let end_char = slots[1].unwrap_or(pos);
                let mut groups = Vec::with_capacity(compiled.num_groups + 1);
                for g in 0..=compiled.num_groups {
                    let span = match (slots[g * 2], slots[g * 2 + 1]) {
                        (Some(s), Some(e)) if s <= e => Some((char_bytes[s], char_bytes[e])),
                        _ => None,
                    };
                    groups.push(span);
                }
                return Some(WolfRegexMatch {
                    start_char,
                    end_char,
                    start_byte: char_bytes[start_char],
                    end_byte: char_bytes[end_char],
                    groups,
                });
            }
        };
        if !matched_step {
            let frame = stack.pop()?;
            pc = frame.pc;
            pos = frame.pos;
            slots = frame.slots;
            loop_marks = frame.loop_marks;
        }
    }
}

fn prepare_haystack_chars(haystack: &str) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::with_capacity(haystack.len());
    let mut bytes = Vec::with_capacity(haystack.len() + 1);
    for (byte_idx, ch) in haystack.char_indices() {
        chars.push(ch);
        bytes.push(byte_idx);
    }
    bytes.push(haystack.len());
    (chars, bytes)
}

fn search_compiled_from(
    compiled: &CompiledRegex,
    chars: &[char],
    char_bytes: &[usize],
    from_char: usize,
    steps: &mut usize,
) -> Option<WolfRegexMatch> {
    for start in from_char..=chars.len() {
        if *steps > MAX_REGEX_STEPS {
            return None;
        }
        if let Some(m) = exec_regex_at(compiled, chars, char_bytes, start, steps) {
            return Some(m);
        }
    }
    None
}

/// Searches for the leftmost match of ECMAScript-subset `pattern` inside `haystack`
/// with a strict 100,000-step execution cap (zero-dependency, safe against ReDoS).
pub(crate) fn wolf_regex_search(haystack: &str, pattern: &str) -> Option<WolfRegexMatch> {
    let compiled = RegexCompiler::compile(pattern)?;
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut steps = 0usize;
    search_compiled_from(&compiled, &chars, &char_bytes, 0, &mut steps)
}

/// Returns `true` iff ECMAScript-subset `pattern` matches the entire `haystack` (`std::regex_match`,
/// matching native `GamePro.exe 3.73` `op=112 op==6`), bounded by [`MAX_REGEX_STEPS`].
pub(crate) fn wolf_regex_matches(haystack: &str, pattern: &str) -> bool {
    let Some(compiled) = RegexCompiler::compile_full_match(pattern) else {
        return false;
    };
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut steps = 0usize;
    exec_regex_at(&compiled, &chars, &char_bytes, 0, &mut steps).is_some()
}

/// Runs up to `max_searches` non-overlapping ECMAScript regex searches inside `haystack` and
/// collects capture groups `1..N` (up to `max_captures` total entries), matching WOLF 3.72
/// `op=122 flags=0x40500` (`sub_9F6850` `0x9fa036..0x9fa25d`).
pub(crate) fn wolf_regex_find_all_captures(
    haystack: &str,
    pattern: &str,
    max_searches: usize,
    max_captures: usize,
) -> Vec<String> {
    let Some(compiled) = RegexCompiler::compile(pattern) else {
        return Vec::new();
    };
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut results = Vec::new();
    let mut search_pos = 0usize;
    let mut searches = 0usize;
    let mut steps = 0usize;
    while results.len() < max_captures
        && searches < max_searches
        && search_pos <= chars.len()
        && steps <= MAX_REGEX_STEPS
    {
        let Some(m) = search_compiled_from(&compiled, &chars, &char_bytes, search_pos, &mut steps)
        else {
            break;
        };
        searches += 1;
        if m.groups.len() > 1 {
            for g in 1..m.groups.len() {
                results.push(m.group(haystack, g).unwrap_or("").to_owned());
                if results.len() >= max_captures {
                    break;
                }
            }
        }
        if m.end_char > m.start_char {
            search_pos = m.end_char;
        } else if m.end_char < chars.len() {
            search_pos = m.end_char + 1;
        } else {
            break;
        }
    }
    results
}

fn expand_regex_replacement(
    replacement: &str,
    haystack: &str,
    m: &WolfRegexMatch,
    num_groups: usize,
) -> String {
    let mut out = String::with_capacity(replacement.len());
    let bytes = replacement.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'$' => {
                    out.push('$');
                    i += 2;
                    continue;
                }
                b'&' | b'0' => {
                    out.push_str(&haystack[m.start_byte..m.end_byte]);
                    i += 2;
                    continue;
                }
                b'`' => {
                    out.push_str(&haystack[..m.start_byte]);
                    i += 2;
                    continue;
                }
                b'\'' => {
                    out.push_str(&haystack[m.end_byte..]);
                    i += 2;
                    continue;
                }
                b'1'..=b'9' => {
                    let d1 = (bytes[i + 1] - b'0') as usize;
                    if i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit() {
                        let d2 = d1 * 10 + (bytes[i + 2] - b'0') as usize;
                        if d2 <= num_groups {
                            if let Some(captured) = m.group(haystack, d2) {
                                out.push_str(captured);
                            }
                            i += 3;
                            continue;
                        }
                    }
                    if let Some(captured) = m.group(haystack, d1) {
                        out.push_str(captured);
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = replacement[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Replaces all non-overlapping matches of `pattern` in `haystack` with `replacement`
/// (supporting `$$`, `$&`, `$0`, `$1..$9`, `` $` ``, `$'`), bounded by [`MAX_REGEX_STEPS`]
/// and [`MAX_STRING_BYTES`]. Invalid regex patterns leave `haystack` unchanged.
pub(crate) fn wolf_regex_replace(
    haystack: &str,
    pattern: &str,
    replacement: &str,
) -> Result<String, WorldError> {
    let Some(compiled) = RegexCompiler::compile(pattern) else {
        return Ok(haystack.to_owned());
    };
    let (chars, char_bytes) = prepare_haystack_chars(haystack);
    let mut out = String::with_capacity(haystack.len());
    let mut last_emitted = 0usize;
    let mut search_pos = 0usize;
    let mut steps = 0usize;

    while search_pos <= chars.len() && steps <= MAX_REGEX_STEPS {
        let Some(m) = search_compiled_from(&compiled, &chars, &char_bytes, search_pos, &mut steps)
        else {
            break;
        };
        let prefix = &haystack[char_bytes[last_emitted]..m.start_byte];
        let rep = expand_regex_replacement(replacement, haystack, &m, compiled.num_groups);
        if out
            .len()
            .saturating_add(prefix.len())
            .saturating_add(rep.len())
            > MAX_STRING_BYTES
        {
            return Err(WorldError::StringLimit {
                limit: MAX_STRING_BYTES,
            });
        }
        out.push_str(prefix);
        out.push_str(&rep);
        last_emitted = m.end_char;
        if m.end_char > m.start_char {
            search_pos = m.end_char;
        } else if m.end_char < chars.len() {
            let ch = chars[m.end_char];
            if out.len().saturating_add(ch.len_utf8()) > MAX_STRING_BYTES {
                return Err(WorldError::StringLimit {
                    limit: MAX_STRING_BYTES,
                });
            }
            out.push(ch);
            last_emitted = m.end_char + 1;
            search_pos = m.end_char + 1;
        } else {
            break;
        }
    }
    let tail = &haystack[char_bytes[last_emitted]..];
    if out.len().saturating_add(tail.len()) > MAX_STRING_BYTES {
        return Err(WorldError::StringLimit {
            limit: MAX_STRING_BYTES,
        });
    }
    out.push_str(tail);
    Ok(out)
}
