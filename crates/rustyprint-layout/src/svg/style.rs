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

/// The most comments the library's selector tokenizer may read one after another before
/// it gives the next token. It recurses once for each, and for the white space and the
/// commas and braces it stops at, with no limit, so a long chain of comments in a selector
/// overflows the stack of a build that does not turn that recursion into a loop. Selectors
/// people write chain a comment or two.
pub(crate) const MAX_COMMENT_CHAIN: usize = 64;

/// A selector in which the library's tokenizer would recurse more than
/// [`MAX_COMMENT_CHAIN`] times for one token.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommentChain;

/// A rule entry the library tests every element against: one selector of a list, with the
/// declarations of its block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry<'a> {
    /// Its compound selectors.
    pub components: u64,
    /// How many of them come after a descendant step.
    pub descendants: usize,
    /// The local names of the attributes its class, id and attribute selectors look up,
    /// once for each such selector.
    pub attributes: Vec<&'a str>,
    /// Its `:first-child` selectors and adjacent sibling steps, each of which steps back
    /// over the nodes before an element to the element before it.
    pub siblings: u64,
    /// The declarations of its block.
    pub declarations: u64,
    /// The attributes applying those declarations writes: eighteen at most for `font`,
    /// three for `marker`, one for any other.
    pub inserts: u64,
    /// Those of them whose value may be `inherit`, which the library resolves by searching
    /// the ancestors for the attribute: those of a declaration with the word in its value,
    /// one for `font`.
    pub inherits: u64,
}

impl Entry<'_> {
    /// The most steps one test of the entry against an element with at most `ancestors`
    /// ancestors takes: `c · C(a + k, k)`.
    pub fn tests(&self, ancestors: usize) -> u64 {
        self.components.saturating_mul(choose(
            ancestors.saturating_add(self.descendants),
            self.descendants,
        ))
    }
}

/// A style sheet as the library reads it, for what matching it costs.
#[derive(Debug, Default)]
pub(crate) struct Sheet<'a> {
    /// The rule entries the library tests elements against: those with declarations.
    pub entries: Vec<Entry<'a>>,
    /// The property names its declarations set.
    pub properties: std::collections::HashSet<&'a str>,
}

/// The attributes the library writes for a declaration of the property `name`: `font`
/// resets twelve properties and sets up to six; `marker` sets three.
pub(crate) fn written(name: &str) -> u64 {
    match name {
        "font" => 18,
        "marker" => 3,
        _ => 1,
    }
}

/// The attributes the library may resolve as `inherit` for a declaration of the property
/// `name` whose value has the word in it: of those `font` writes, the reset ones take fixed
/// values and the style, variant, weight, stretch and size only keywords and lengths, so
/// only the font family, which takes what follows the size; `marker` sets three to its
/// value.
fn inherited(name: &str) -> u64 {
    match name {
        "font" => 1,
        _ => written(name),
    }
}

/// The style sheet `text` as the library reads it, or [`CommentChain`] if reading it would
/// recurse too deeply.
pub(crate) fn sheet(text: &str) -> Result<Sheet<'_>, CommentChain> {
    let mut sheet = Sheet::default();
    for set in rule_sets(text)? {
        if set.declarations == 0 {
            // The library drops entries without declarations before testing any.
            continue;
        }
        sheet.properties.extend(set.properties);
        for selector in set.selectors {
            sheet.entries.push(Entry {
                components: selector.components,
                descendants: selector.descendants,
                attributes: selector.attributes,
                siblings: selector.siblings,
                declarations: set.declarations,
                inserts: set.inserts,
                inherits: set.inherits,
            });
        }
    }
    Ok(sheet)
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

/// A selector as the library reads it: how many compound selectors it has, how many of
/// them come after a descendant step, the attributes it looks up and its sibling steps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Selector<'a> {
    components: u64,
    descendants: usize,
    attributes: Vec<&'a str>,
    siblings: u64,
}

/// One rule set: the selectors of its comma-separated list that the library reads, and
/// the declarations of its block.
#[derive(Debug, PartialEq, Eq)]
struct RuleSet<'a> {
    selectors: Vec<Selector<'a>>,
    declarations: u64,
    inserts: u64,
    inherits: u64,
    properties: Vec<&'a str>,
}

/// The rule sets of the style sheet `text`, as the library's parser finds them.
fn rule_sets(text: &str) -> Result<Vec<RuleSet<'_>>, CommentChain> {
    let mut sets = Vec::new();
    let mut s = Stream::new(text);
    let mut chain = 0;
    if s.skip_spaces_and_comments().is_err() {
        return Ok(sets);
    }
    while !s.at_end() {
        if s.skip_spaces_and_comments().is_err() {
            break;
        }
        let before = s.pos;
        let _ = statement(&mut s, &mut sets, &mut chain);
        if chain > MAX_COMMENT_CHAIN {
            return Err(CommentChain);
        }
        if s.pos == before {
            // The library's parser always moves on; this never happens.
            s.advance(1);
        }
    }
    Ok(sets)
}

/// The failure of a step of the parse, after which the library's parser moves on.
#[derive(Debug)]
struct Failed;

type Step<T = ()> = Result<T, Failed>;

fn statement<'a>(s: &mut Stream<'a>, sets: &mut Vec<RuleSet<'a>>, chain: &mut usize) -> Step {
    if s.curr() == Some(b'@') {
        s.advance(1);
        at_rule(s)
    } else {
        rule_set(s, sets, chain)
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
fn rule_set<'a>(s: &mut Stream<'a>, sets: &mut Vec<RuleSet<'a>>, chain: &mut usize) -> Step {
    let mut selectors = Vec::new();
    // The library reads selectors while a comma follows, or while it has read none.
    while s.curr().ok_or(Failed)? == b',' || selectors.is_empty() {
        if s.curr() == Some(b',') {
            s.advance(1);
        }
        let (read, offset, longest) = selector(s.tail());
        *chain = (*chain).max(longest);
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
    let read = declarations(s);
    s.try_byte(b'}');
    let inserts = read
        .iter()
        .fold(0u64, |sum, &(name, _)| sum.saturating_add(written(name)));
    let inherits = read
        .iter()
        .filter(|&&(_, inherits)| inherits)
        .fold(0u64, |sum, &(name, _)| sum.saturating_add(inherited(name)));
    sets.push(RuleSet {
        selectors,
        declarations: read.len() as u64,
        inserts,
        inherits,
        properties: read.iter().map(|&(name, _)| name).collect(),
    });
    Ok(())
}

/// The declarations of a block, up to its `}`, or to the end of the block after one that
/// cannot be read: their property names, and whether their values may be `inherit`.
fn declarations<'a>(s: &mut Stream<'a>) -> Vec<(&'a str, bool)> {
    let mut names = Vec::new();
    while !s.at_end() && s.curr() != Some(b'}') {
        if let Ok(read) = declaration(s) {
            names.push(read);
        } else {
            until_block_end(s);
            break;
        }
    }
    names
}

/// A declaration; its property name, and whether its value may set an attribute to
/// `inherit`: whether the word is in it.
fn declaration<'a>(s: &mut Stream<'a>) -> Step<(&'a str, bool)> {
    s.skip_spaces_and_comments()?;
    if s.curr() == Some(b'*') {
        s.advance(1);
    }
    let name = s.ident()?;
    s.skip_spaces_and_comments()?;
    s.byte(b':')?;
    s.skip_spaces_and_comments()?;
    let start = s.pos;
    let mut end = s.pos;
    while term(s).is_ok() {
        end = s.pos;
        s.skip_spaces_and_comments()?;
    }
    let value = s.text.get(start..end).unwrap_or_default().trim();
    // The library resolves a value of `inherit` by searching the ancestors, and the `font`
    // shorthand sets the font family to what follows its size, which may be `inherit`.
    // Any value with the word in it is taken as one that searches.
    let (empty, inherits) = (value.is_empty(), value.contains("inherit"));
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
    if empty {
        Err(Failed)
    } else {
        Ok((name, inherits))
    }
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
enum Token<'a> {
    /// A type or universal selector, which starts a compound selector.
    Compound,
    /// A class, id, attribute or pseudo-class selector, which adds to a compound one.
    Sub(Sub<'a>),
    Descendant,
    /// A child step, or with `sibling` an adjacent sibling step: either tries one element.
    Single {
        sibling: bool,
    },
}

/// What a class, id, attribute or pseudo-class selector does when tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub<'a> {
    /// Looks up the attribute of this local name: `class`, `id`, or one named.
    Attribute(&'a str),
    /// `:first-child`: steps back to the element before.
    FirstChild,
    /// Another pseudo-class, which the library answers at once.
    Other,
}

/// A combinator before a compound selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step2 {
    None,
    Descendant,
    Single,
}

/// The selector at the start of `text`, if the library reads one there, where reading it
/// stopped, and the most times the library's tokenizer recursed for one token.
fn selector(text: &str) -> (Option<Selector<'_>>, usize, usize) {
    let mut tokens = Tokens {
        s: Stream::new(text),
        after_combinator: true,
        finished: false,
        chain: 0,
    };
    let mut components = 0u64;
    let mut descendants = 0usize;
    let mut attributes = Vec::new();
    let mut siblings = 0u64;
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
            Err(Failed) => return (None, tokens.s.pos, tokens.chain),
            Ok(Token::Compound) => {
                push(combinator, &mut components);
                combinator = Step2::None;
            }
            Ok(Token::Sub(sub)) => {
                match sub {
                    Sub::Attribute(name) => attributes.push(name),
                    Sub::FirstChild => siblings = siblings.saturating_add(1),
                    Sub::Other => {}
                }
                if combinator != Step2::None || components == 0 {
                    push(combinator, &mut components);
                    combinator = Step2::None;
                }
            }
            Ok(Token::Descendant) => combinator = Step2::Descendant,
            Ok(Token::Single { sibling }) => {
                if sibling {
                    siblings = siblings.saturating_add(1);
                }
                combinator = Step2::Single;
            }
        }
    }
    if components == 0 || first_combinator != Step2::None {
        return (None, tokens.s.pos, tokens.chain);
    }
    (
        Some(Selector {
            components,
            descendants,
            attributes,
            siblings,
        }),
        tokens.s.pos,
        tokens.chain,
    )
}

/// The library's selector tokenizer, written as a loop. Where the library calls itself
/// again for the next token, this goes round the loop, and counts it in `chain`.
struct Tokens<'a> {
    s: Stream<'a>,
    after_combinator: bool,
    finished: bool,
    /// The most times the library would have called itself for one token.
    chain: usize,
}

impl<'a> Tokens<'a> {
    fn fail(&mut self) -> Option<Step<Token<'a>>> {
        self.finished = true;
        Some(Err(Failed))
    }

    fn next(&mut self) -> Option<Step<Token<'a>>> {
        let mut depth = 0usize;
        loop {
            self.chain = self.chain.max(depth);
            depth += 1;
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
                    let name = if c == b'#' { "id" } else { "class" };
                    return Some(Ok(Token::Sub(Sub::Attribute(name))));
                }
                b'[' => {
                    self.after_combinator = false;
                    self.s.advance(1);
                    return match self.attribute() {
                        Ok(name) => Some(Ok(Token::Sub(Sub::Attribute(name)))),
                        Err(Failed) => self.fail(),
                    };
                }
                b':' => {
                    self.after_combinator = false;
                    self.s.advance(1);
                    return Some(match self.pseudo_class() {
                        Ok(sub) => Ok(Token::Sub(sub)),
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
                    return Some(Ok(Token::Single { sibling: c == b'+' }));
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

    /// An attribute selector after `[`; the attribute's name.
    fn attribute(&mut self) -> Step<&'a str> {
        let name = self.s.ident()?;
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
        self.s.byte(b']')?;
        Ok(name)
    }

    /// A pseudo-class after `:`: those the library knows, and `lang(…)`.
    fn pseudo_class(&mut self) -> Step<Sub<'a>> {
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
            return Ok(Sub::Other);
        }
        match ident {
            "first-child" => Ok(Sub::FirstChild),
            "link" | "visited" | "hover" | "active" | "focus" => Ok(Sub::Other),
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
            .unwrap()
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
    fn strings_and_comments_hide_commas_and_braces_as_in_the_library() {
        // Grouped selector lists and compound/combinator splitting.
        assert_eq!(
            shape("a, b ,c{fill:red; stroke:blue}"),
            [(vec![(1, 0), (1, 0), (1, 0)], 2)],
            "selector list splits into three entries"
        );
        assert_eq!(
            shape("g path, svg > g .x{fill:red}"),
            [(vec![(2, 1), (3, 1)], 1)],
            "descendant and child combinators"
        );
        assert_eq!(
            shape("rect.a#b[c='d']:first-child{fill:red}"),
            [(vec![(1, 0)], 1)],
            "single compound selector"
        );
        assert_eq!(
            shape(".a .b{fill:red}"),
            [(vec![(2, 1)], 1)],
            "class descendant"
        );
        assert_eq!(
            shape("a + b > c{fill:red}"),
            [(vec![(3, 0)], 1)],
            "adjacent and child combinators"
        );
        // A comma and a brace in an attribute value, and in a comment between selectors.
        assert_eq!(
            shape("g [a=',{'] path, b/* , { */ c{fill:red}"),
            [(vec![(3, 2), (2, 1)], 1)],
            "commas and braces inside attribute string and comment"
        );
        // A quote after a backslash does not end a string.
        assert_eq!(
            shape(r"[a='\',b'] g{fill:red}"),
            [(vec![(2, 1)], 1)],
            "escaped quote in string"
        );
        // A brace in a string in a declaration ends the block early, for the library too.
        assert_eq!(
            shape("a{content:'}'; fill:red} b, c{fill:red}"),
            shape("a{content:'}'; fill:red}")
                .into_iter()
                .chain(shape("b, c{fill:red}"))
                .collect::<Vec<_>>(),
            "brace in declaration string"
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
    fn entries_say_what_testing_and_applying_them_takes() {
        let read = sheet("a,b{fill:red;font:12px serif} svg g path{marker:url(#m)} c{}").unwrap();
        assert_eq!(read.properties.len(), 3);
        let all = read.entries;
        assert_eq!(all.len(), 3, "empty rule block must be omitted");
        // Shorthand `font` expands into multiple inserted declarations; `marker` into start/mid/end.
        assert!(
            all[0].inserts > all[0].declarations,
            "font shorthand inserts more declarations than written: {:?}",
            all[0]
        );
        assert!(
            all[2].inserts > all[2].declarations,
            "marker shorthand expands into multiple markers: {:?}",
            all[2]
        );
        // Descendant combinator tests grow sharply with depth compared to a simple selector.
        let simple_tests = all[0].tests(10);
        let descendant_shallow = all[2].tests(4);
        let descendant_deep = all[2].tests(10);
        assert_eq!(simple_tests, 1);
        assert!(
            descendant_deep > descendant_shallow && descendant_shallow > simple_tests,
            "descendant tests must grow with depth: simple={simple_tests}, d4={descendant_shallow}, d10={descendant_deep}"
        );
        assert_eq!((all[0].inherits, all[2].inherits), (0, 0));

        // Explicit `inherit` declarations count towards ancestor-search inherits.
        let inheriting = sheet("rect{fill:inherit; stroke : inherit !important; color:red}")
            .unwrap()
            .entries;
        assert_eq!(inheriting[0].inserts, 3);
        assert_eq!(inheriting[0].inherits, 2);
    }

    #[test]
    fn entries_name_the_attributes_they_look_up_and_their_sibling_steps() {
        let all = sheet(".a#b[fill~='x'] rect:first-child + g:hover{fill:red}")
            .unwrap()
            .entries;
        assert_eq!(all[0].attributes, ["class", "id", "fill"]);
        assert_eq!(all[0].siblings, 2);
        assert_eq!(all[0].components, 3);
    }

    #[test]
    fn a_long_chain_of_comments_in_a_selector_is_refused() {
        let chained = |n: usize| format!("a{}b{{fill:red}}", "/**/".repeat(n));
        // The tokenizer reads the chain from the `/` after `a`: one recursion per comment,
        // and one more for the name after it, which is then a type selector without a
        // combinator, as in the library.
        assert!(sheet(&chained(MAX_COMMENT_CHAIN - 1)).is_ok());
        assert_eq!(
            sheet(&chained(MAX_COMMENT_CHAIN + 1)).err(),
            Some(CommentChain)
        );
        // Comments after white space are read in a loop by the library too.
        let spaced = format!("a {}b{{fill:red}}", "/**/".repeat(10_000));
        assert!(sheet(&spaced).is_ok());
        // A chain between rules is skipped by a loop, not the tokenizer.
        let between = format!("a{{fill:red}}{}b{{fill:red}}", "/**/".repeat(10_000));
        assert!(sheet(&between).is_ok());
    }
}
