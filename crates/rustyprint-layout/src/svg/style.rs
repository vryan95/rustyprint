//! How much work the style sheets of an SVG make for the SVG library before anything is
//! drawn, worked out before the library reads them.
//!
//! The library parses each `<style>` element's text into rule entries, one for each selector
//! of a comma-separated list, each with its own copy of the block's declarations, and then
//! tests every entry against every element, applying the declarations of those that match.
//! Testing a selector with descendant steps tries the rest of the selector at every ancestor
//! in turn, with no memory of what it tried, so one test can take as many steps as there
//! are ways to choose ancestors for those steps.
//!
//! The parse below follows that of the library's style sheet parser step by step, so that
//! it finds the same rule entries in the same places, however strings, comments and braces
//! fall; it only counts. For one entry of `c` compound selectors, `k` of them after a
//! descendant step, in a block of `d` declarations, testing one element whose ancestors
//! number at most `a` takes at most `c · C(a + k, k)` steps, and applying it at most `d`.

/// The work the style sheet `text` makes for each element tested against it, in an SVG
/// whose elements have at most `ancestors` ancestors: the sum, over its rule entries that
/// have declarations, of the steps one test of the entry can take and its declarations.
pub(crate) fn work_per_element(text: &str, ancestors: usize) -> u64 {
    let mut work = 0u64;
    for set in rule_sets(text) {
        if set.declarations == 0 {
            // The library drops entries without declarations before testing any.
            continue;
        }
        for selector in &set.selectors {
            let tests = selector.components.saturating_mul(choose(
                ancestors.saturating_add(selector.descendants),
                selector.descendants,
            ));
            work = work.saturating_add(tests).saturating_add(set.declarations);
        }
    }
    work
}

/// `C(n, k)`, or `u64::MAX` if it is larger.
fn choose(n: usize, k: usize) -> u64 {
    let k = k.min(n.saturating_sub(k));
    let mut value = 1u128;
    for i in 1..=k {
        // `C(n - k + i, i)` at each step, a whole number.
        let Some(product) = value.checked_mul((n - k + i) as u128) else {
            return u64::MAX;
        };
        value = product / (i as u128);
        if value > u128::from(u64::MAX) {
            return u64::MAX;
        }
    }
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// A selector as the library reads it: how many compound selectors it has, and how many of
/// them come after a descendant step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selector {
    components: u64,
    descendants: usize,
}

/// One rule set: the selectors of its comma-separated list that the library reads, and
/// the declarations of its block.
#[derive(Debug, PartialEq, Eq)]
struct RuleSet {
    selectors: Vec<Selector>,
    declarations: u64,
}

/// The rule sets of the style sheet `text`, as the library's parser finds them.
fn rule_sets(text: &str) -> Vec<RuleSet> {
    let mut sets = Vec::new();
    let mut s = Stream::new(text);
    if s.skip_spaces_and_comments().is_err() {
        return sets;
    }
    while !s.at_end() {
        if s.skip_spaces_and_comments().is_err() {
            break;
        }
        let before = s.pos;
        let _ = statement(&mut s, &mut sets);
        if s.pos == before {
            // The library's parser always moves on; this never happens.
            s.advance(1);
        }
    }
    sets
}

/// The failure of a step of the parse, after which the library's parser moves on.
#[derive(Debug)]
struct Failed;

type Step<T = ()> = Result<T, Failed>;

fn statement(s: &mut Stream, sets: &mut Vec<RuleSet>) -> Step {
    if s.curr() == Some(b'@') {
        s.advance(1);
        at_rule(s)
    } else {
        rule_set(s, sets)
    }
}

/// An at-rule, which the library skips: to a `;`, or past a block.
fn at_rule(s: &mut Stream) -> Step {
    s.ident()?;
    s.skip_bytes(|c| c != b';' && c != b'{');
    match s.curr().ok_or(Failed)? {
        b';' => s.advance(1),
        b'{' => {
            s.try_byte(b'{');
            until_block_end(s);
        }
        _ => {}
    }
    Ok(())
}

/// A rule set: selectors separated by commas, then a block of declarations. Selectors read
/// before the text ends are dropped with it: they have no declarations.
fn rule_set(s: &mut Stream, sets: &mut Vec<RuleSet>) -> Step {
    let mut selectors = Vec::new();
    // The library reads selectors while a comma follows, or while it has read none.
    while s.curr().ok_or(Failed)? == b',' || selectors.is_empty() {
        if s.curr() == Some(b',') {
            s.advance(1);
        }
        let (read, offset) = selector(s.tail());
        s.advance(offset);
        s.skip_spaces();
        selectors.extend(read);
        match s.curr().ok_or(Failed)? {
            b'{' => break,
            b',' => {}
            _ => {
                s.skip_bytes(|c| c != b'{');
                break;
            }
        }
    }
    s.try_byte(b'{');
    let declarations = declarations(s);
    s.try_byte(b'}');
    sets.push(RuleSet {
        selectors,
        declarations,
    });
    Ok(())
}

/// The declarations of a block, up to its `}`, or to the end of the block after one that
/// cannot be read.
fn declarations(s: &mut Stream) -> u64 {
    let mut count = 0u64;
    while !s.at_end() && s.curr() != Some(b'}') {
        if declaration(s).is_ok() {
            count = count.saturating_add(1);
        } else {
            until_block_end(s);
            break;
        }
    }
    count
}

fn declaration(s: &mut Stream) -> Step {
    s.skip_spaces_and_comments()?;
    if s.curr() == Some(b'*') {
        s.advance(1);
    }
    s.ident()?;
    s.skip_spaces_and_comments()?;
    s.byte(b':')?;
    s.skip_spaces_and_comments()?;
    let start = s.pos;
    let mut end = s.pos;
    while term(s).is_ok() {
        end = s.pos;
        s.skip_spaces_and_comments()?;
    }
    let empty = s
        .text
        .get(start..end)
        .is_none_or(|value| value.trim().is_empty());
    s.skip_spaces_and_comments()?;
    if s.curr() == Some(b'!') {
        s.advance(1);
        s.skip_spaces_and_comments()?;
        if s.tail().starts_with("important") {
            s.advance(9);
        }
    }
    s.skip_spaces_and_comments()?;
    while s.curr() == Some(b';') {
        s.advance(1);
        s.skip_spaces_and_comments()?;
    }
    s.skip_spaces_and_comments()?;
    if empty { Err(Failed) } else { Ok(()) }
}

fn term(s: &mut Stream) -> Step {
    match s.curr().ok_or(Failed)? {
        b'#' => {
            s.advance(1);
            if s.ident().is_err() {
                // A hex color.
                while s.curr().is_some_and(|c| c.is_ascii_hexdigit()) {
                    s.advance(1);
                }
            }
        }
        b'+' | b'-' | b'0'..=b'9' | b'.' => {
            s.advance(1);
            s.skip_bytes(|c| c.is_ascii_digit());
            if s.curr() == Some(b'.') {
                s.advance(1);
                s.skip_bytes(|c| c.is_ascii_digit());
            }
            if s.curr() == Some(b'%') {
                s.advance(1);
            } else {
                let _ = s.ident();
            }
        }
        b'\'' | b'"' => s.string()?,
        b',' => s.advance(1),
        _ => {
            s.ident()?;
            // A function.
            if s.curr() == Some(b'(') {
                s.skip_bytes(|c| c != b')');
                s.byte(b')')?;
            }
        }
    }
    Ok(())
}

/// To the `}` that ends the block, counting the braces inside it, past that `}`.
fn until_block_end(s: &mut Stream) {
    let mut braces = 0usize;
    while let Some(c) = s.curr() {
        match c {
            b'{' => braces += 1,
            b'}' if braces == 0 => break,
            b'}' => braces -= 1,
            _ => {}
        }
        s.advance(1);
    }
    s.try_byte(b'}');
}

/// A token of a selector, as the library's selector tokenizer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// A type or universal selector, which starts a compound selector.
    Compound,
    /// A class, id, attribute or pseudo-class selector, which adds to a compound one.
    Sub,
    Descendant,
    /// A child or adjacent sibling step, which tries one element only.
    Single,
}

/// A combinator before a compound selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step2 {
    None,
    Descendant,
    Single,
}

/// The selector at the start of `text`, if the library reads one there, and where reading
/// it stopped.
fn selector(text: &str) -> (Option<Selector>, usize) {
    let mut tokens = Tokens {
        s: Stream::new(text),
        after_combinator: true,
        finished: false,
    };
    let mut components = 0u64;
    let mut descendants = 0usize;
    let mut first_combinator = Step2::None;
    let mut combinator = Step2::None;
    let mut push = |combinator: Step2, components: &mut u64| {
        if *components == 0 {
            first_combinator = combinator;
        }
        *components = components.saturating_add(1);
        if combinator == Step2::Descendant {
            descendants = descendants.saturating_add(1);
        }
    };
    while let Some(token) = tokens.next() {
        match token {
            Err(Failed) => return (None, tokens.s.pos),
            Ok(Token::Compound) => {
                push(combinator, &mut components);
                combinator = Step2::None;
            }
            Ok(Token::Sub) => {
                if combinator != Step2::None || components == 0 {
                    push(combinator, &mut components);
                    combinator = Step2::None;
                }
            }
            Ok(Token::Descendant) => combinator = Step2::Descendant,
            Ok(Token::Single) => combinator = Step2::Single,
        }
    }
    if components == 0 || first_combinator != Step2::None {
        return (None, tokens.s.pos);
    }
    (
        Some(Selector {
            components,
            descendants,
        }),
        tokens.s.pos,
    )
}

/// The library's selector tokenizer, written as a loop.
struct Tokens<'a> {
    s: Stream<'a>,
    after_combinator: bool,
    finished: bool,
}

impl Tokens<'_> {
    fn fail(&mut self) -> Option<Step<Token>> {
        self.finished = true;
        Some(Err(Failed))
    }

    fn next(&mut self) -> Option<Step<Token>> {
        loop {
            if self.finished || self.s.at_end() {
                if self.after_combinator {
                    self.after_combinator = false;
                    return Some(Err(Failed));
                }
                return None;
            }
            let c = self.s.curr()?;
            match c {
                b'*' => {
                    if !self.after_combinator {
                        return self.fail();
                    }
                    self.after_combinator = false;
                    self.s.advance(1);
                    return Some(Ok(Token::Compound));
                }
                b'#' | b'.' => {
                    self.after_combinator = false;
                    self.s.advance(1);
                    if self.s.ident().is_err() {
                        return self.fail();
                    }
                    return Some(Ok(Token::Sub));
                }
                b'[' => {
                    self.after_combinator = false;
                    self.s.advance(1);
                    if self.attribute().is_err() {
                        return self.fail();
                    }
                    return Some(Ok(Token::Sub));
                }
                b':' => {
                    self.after_combinator = false;
                    self.s.advance(1);
                    return Some(match self.pseudo_class() {
                        Ok(()) => Ok(Token::Sub),
                        Err(Failed) => {
                            self.finished = true;
                            Err(Failed)
                        }
                    });
                }
                b'>' | b'+' => {
                    if self.after_combinator {
                        self.after_combinator = false;
                        return self.fail();
                    }
                    self.s.advance(1);
                    self.after_combinator = true;
                    return Some(Ok(Token::Single));
                }
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0C' => {
                    self.s.skip_spaces();
                    if self.after_combinator {
                        continue;
                    }
                    while self.s.curr() == Some(b'/') {
                        if self.s.comment().is_err() {
                            return self.fail();
                        }
                        self.s.skip_spaces();
                    }
                    match self.s.curr() {
                        Some(b'>' | b'+' | b',' | b'{') | None => continue,
                        Some(_) => {
                            self.after_combinator = true;
                            return Some(Ok(Token::Descendant));
                        }
                    }
                }
                b'/' => {
                    if self.s.next() == Some(b'*') {
                        if self.s.comment().is_err() {
                            return self.fail();
                        }
                    } else {
                        self.finished = true;
                    }
                }
                b',' | b'{' => self.finished = true,
                _ => {
                    if self.s.ident().is_err() || !self.after_combinator {
                        return self.fail();
                    }
                    self.after_combinator = false;
                    return Some(Ok(Token::Compound));
                }
            }
        }
    }

    /// An attribute selector after `[`.
    fn attribute(&mut self) -> Step {
        self.s.ident()?;
        match self.s.curr().ok_or(Failed)? {
            b']' => {}
            b'=' => {
                self.s.advance(1);
                self.s.string()?;
            }
            b'~' | b'|' => {
                self.s.advance(1);
                self.s.byte(b'=')?;
                self.s.string()?;
            }
            _ => return Err(Failed),
        }
        self.s.byte(b']')
    }

    /// A pseudo-class after `:`: those the library knows, and `lang(…)`.
    fn pseudo_class(&mut self) -> Step {
        let ident = self.s.ident()?;
        if ident == "lang" {
            self.s.byte(b'(')?;
            let start = self.s.pos;
            self.s.skip_bytes(|c| c != b')');
            let lang = self.s.text.get(start..self.s.pos).unwrap_or_default();
            self.s.byte(b')')?;
            if lang.trim().is_empty() {
                return Err(Failed);
            }
            return Ok(());
        }
        match ident {
            "first-child" | "link" | "visited" | "hover" | "active" | "focus" => Ok(()),
            _ => Err(Failed),
        }
    }
}

/// A position in a style sheet, moving forward, with the steps of the library's own.
struct Stream<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Stream<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }

    fn at_end(&self) -> bool {
        self.pos >= self.text.len()
    }

    fn curr(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn next(&self) -> Option<u8> {
        self.text
            .as_bytes()
            .get(self.pos.saturating_add(1))
            .copied()
    }

    fn advance(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.text.len());
    }

    fn tail(&self) -> &'a str {
        self.text.get(self.pos..).unwrap_or_default()
    }

    fn byte(&mut self, c: u8) -> Step {
        if self.curr() != Some(c) {
            return Err(Failed);
        }
        self.advance(1);
        Ok(())
    }

    fn try_byte(&mut self, c: u8) {
        if self.curr() == Some(c) {
            self.advance(1);
        }
    }

    fn skip_bytes(&mut self, f: impl Fn(u8) -> bool) {
        while self.curr().is_some_and(&f) {
            self.advance(1);
        }
    }

    fn skip_spaces(&mut self) {
        self.skip_bytes(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0C'));
    }

    fn skip_spaces_and_comments(&mut self) -> Step {
        self.skip_spaces();
        while self.curr() == Some(b'/') && self.next() == Some(b'*') {
            self.comment()?;
            self.skip_spaces();
        }
        Ok(())
    }

    /// An identifier: an optional `-`, then a name start and name characters. As in the
    /// library, a `-` read before a failure stays read.
    fn ident(&mut self) -> Step<&'a str> {
        let start = self.pos;
        if self.curr() == Some(b'-') {
            self.advance(1);
        }
        let mut chars = self.tail().chars();
        if let Some(c) = chars.next() {
            if is_name_start(c) {
                self.advance(c.len_utf8());
            } else {
                return Err(Failed);
            }
        }
        for c in chars {
            if is_name_char(c) {
                self.advance(c.len_utf8());
            } else {
                break;
            }
        }
        if start == self.pos {
            return Err(Failed);
        }
        Ok(self.text.get(start..self.pos).unwrap_or_default())
    }

    /// A quoted string, a quote after a backslash not ending it, or else an identifier.
    fn string(&mut self) -> Step {
        let quote = self.curr().ok_or(Failed)?;
        if quote != b'\'' && quote != b'"' {
            return self.ident().map(|_| ());
        }
        let mut prev = quote;
        self.advance(1);
        while let Some(c) = self.curr() {
            if c == quote && prev != b'\\' {
                break;
            }
            prev = c;
            self.advance(1);
        }
        self.byte(quote)
    }

    /// A comment, from `/*` past `*/`.
    fn comment(&mut self) -> Step {
        self.byte(b'/')?;
        self.byte(b'*')?;
        while !self.at_end() {
            if self.curr() == Some(b'*') && self.next() == Some(b'/') {
                break;
            }
            self.advance(1);
        }
        self.byte(b'*')?;
        self.byte(b'/')
    }
}

/// The library's identifier start: a letter, `_`, or a character past U+00ED.
fn is_name_start(c: char) -> bool {
    matches!(c, '_' | 'a'..='z' | 'A'..='Z') || c as u32 > 237
}

fn is_name_char(c: char) -> bool {
    matches!(c, '_' | 'a'..='z' | 'A'..='Z' | '0'..='9' | '-') || c as u32 > 237
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(text: &str) -> Vec<(Vec<(u64, usize)>, u64)> {
        rule_sets(text)
            .into_iter()
            .map(|set| {
                (
                    set.selectors
                        .iter()
                        .map(|s| (s.components, s.descendants))
                        .collect(),
                    set.declarations,
                )
            })
            .collect()
    }

    #[test]
    fn each_selector_of_a_list_is_an_entry() {
        assert_eq!(
            shape("a, b ,c{fill:red; stroke:blue}"),
            [(vec![(1, 0), (1, 0), (1, 0)], 2)]
        );
        assert_eq!(
            shape("g path, svg > g .x{fill:red}"),
            [(vec![(2, 1), (3, 1)], 1)]
        );
        // A class, an id, an attribute and a pseudo-class add to the compound before them.
        assert_eq!(
            shape("rect.a#b[c='d']:first-child{fill:red}"),
            [(vec![(1, 0)], 1)]
        );
        // On their own, they start one.
        assert_eq!(shape(".a .b{fill:red}"), [(vec![(2, 1)], 1)]);
        assert_eq!(shape("a + b > c{fill:red}"), [(vec![(3, 0)], 1)]);
    }

    #[test]
    fn strings_and_comments_hide_commas_and_braces_as_in_the_library() {
        // A comma and a brace in an attribute value, and in a comment between selectors.
        assert_eq!(
            shape("g [a=',{'] path, b/* , { */ c{fill:red}"),
            [(vec![(3, 2), (2, 1)], 1)]
        );
        // A quote after a backslash does not end a string.
        assert_eq!(shape(r"[a='\',b'] g{fill:red}"), [(vec![(2, 1)], 1)]);
        // A brace in a string in a declaration ends the block early, for the library too.
        assert_eq!(
            shape("a{content:'}'; fill:red} b, c{fill:red}"),
            shape("a{content:'}'; fill:red}")
                .into_iter()
                .chain(shape("b, c{fill:red}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn what_the_library_does_not_read_is_left_out() {
        // An unknown pseudo-class drops its selector, and the library then skips to the
        // block, dropping the selectors after it too.
        assert_eq!(shape("a:nth-child(2), b{fill:red}"), [(vec![], 1)]);
        assert_eq!(shape("b, a:hover{fill:red}"), [(vec![(1, 0), (1, 0)], 1)]);
        // At-rules are skipped, with their blocks.
        assert_eq!(
            shape("@media print { a{fill:red} b{fill:red} } c{fill:red}"),
            [(vec![(1, 0)], 1)]
        );
        // A set the text ends in has no block.
        assert_eq!(shape("a, b"), Vec::new());
        assert_eq!(shape("a{}"), [(vec![(1, 0)], 0)]);
    }

    #[test]
    fn choose_saturates() {
        assert_eq!(choose(5, 2), 10);
        assert_eq!(choose(10, 0), 1);
        assert_eq!(choose(52, 2), 1326);
        assert_eq!(choose(10_000, 5_000), u64::MAX);
    }

    #[test]
    fn work_counts_entries_tests_and_declarations() {
        // Three entries of one compound each, two declarations: three times (1 + 2).
        assert_eq!(work_per_element("a,b,c{fill:red;stroke:blue}", 10), 9);
        // Two descendant steps under at most 10 ancestors: 3 · C(12, 2) + 1.
        assert_eq!(work_per_element("svg g path{fill:red}", 10), 3 * 66 + 1);
        // Entries without declarations are not tested.
        assert_eq!(work_per_element("a,b{}", 10), 0);
    }
}
