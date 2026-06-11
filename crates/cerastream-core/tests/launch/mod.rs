//! A small gst-launch-syntax parser, used **only** by the corpus test to turn a
//! read-only fixture into a [`GraphSpec`] (production never parses launch text).
//! It understands exactly the constructs the 126 fixtures use: `!` links,
//! `key=value` / `key="quoted value"` properties, `mediatype,field=…` caps,
//! named elements (`name=…`), and named-pad references (`mux.`, `demux.video`,
//! `decode.`) for the demux/decode branch topology.

#![allow(dead_code)]

use cerastream_core::graph::{ElementSpec, GraphSpec};

/// Parse a gst-launch string into a [`GraphSpec`] (elements + links).
#[must_use]
pub fn parse_launch(input: &str) -> GraphSpec {
    let tokens = tokenize(input);
    Parser::new(&tokens).run()
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Bang,
    /// `name.` or `name.pad`
    PadRef {
        element: String,
        pad: String,
    },
    /// `key=value`
    Prop {
        key: String,
        value: String,
    },
    /// `mediatype[(...)][,fields]`
    Caps(String),
    /// a bare factory name
    Word(String),
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut raw: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        raw.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.is_empty() {
        raw.push(cur);
    }
    raw.into_iter().map(classify).collect()
}

fn classify(tok: String) -> Token {
    if tok == "!" {
        return Token::Bang;
    }
    if is_caps(&tok) {
        return Token::Caps(tok);
    }
    if let Some((key, value)) = tok.split_once('=') {
        return Token::Prop {
            key: key.to_string(),
            value: value.to_string(),
        };
    }
    if let Some((element, pad)) = pad_ref(&tok) {
        return Token::PadRef { element, pad };
    }
    Token::Word(tok)
}

fn is_caps(tok: &str) -> bool {
    for prefix in ["video/", "audio/", "image/", "text/", "application/"] {
        if tok.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// A pad reference is `ident.` or `ident.pad` with no `=` and no `/`.
fn pad_ref(tok: &str) -> Option<(String, String)> {
    if tok.contains('=') || tok.contains('/') {
        return None;
    }
    let (element, pad) = tok.split_once('.')?;
    if element.is_empty() || !element.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    if !pad.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some((element.to_string(), pad.to_string()))
}

struct Parser<'t> {
    tokens: &'t [Token],
    pos: usize,
    spec: GraphSpec,
    /// gst element name → element index, for pad-ref resolution.
    names: std::collections::HashMap<String, usize>,
    /// pending src side of the next link: (element index, optional src pad).
    prev: Option<(usize, Option<String>)>,
    expect_link: bool,
    /// `… ! name.` link targets whose named element may be declared later;
    /// resolved in a final pass: (from, from_pad, target_name, target_pad).
    deferred_to: Vec<(usize, Option<String>, String, Option<String>)>,
}

impl<'t> Parser<'t> {
    fn new(tokens: &'t [Token]) -> Self {
        Self {
            tokens,
            pos: 0,
            spec: GraphSpec::new(),
            names: std::collections::HashMap::new(),
            prev: None,
            expect_link: false,
            deferred_to: Vec::new(),
        }
    }

    fn run(mut self) -> GraphSpec {
        while self.pos < self.tokens.len() {
            match &self.tokens[self.pos] {
                Token::Bang => {
                    self.expect_link = true;
                    self.pos += 1;
                }
                Token::Caps(caps) => {
                    let caps = caps.clone();
                    self.pos += 1;
                    let idx = self.spec.push(ElementSpec::caps(&caps));
                    self.connect_into(idx);
                    self.prev = Some((idx, None));
                }
                Token::PadRef { element, pad } => {
                    let element = element.clone();
                    let pad = pad.clone();
                    self.pos += 1;
                    self.handle_pad_ref(&element, &pad);
                }
                Token::Word(_) => self.parse_element(),
                Token::Prop { .. } => {
                    // A stray prop with no element; skip defensively.
                    self.pos += 1;
                }
            }
        }
        self.resolve_deferred();
        self.spec
    }

    fn parse_element(&mut self) {
        let Token::Word(factory) = &self.tokens[self.pos] else {
            unreachable!()
        };
        let mut element = ElementSpec::new(factory);
        self.pos += 1;
        let mut name: Option<String> = None;
        while self.pos < self.tokens.len() {
            if let Token::Prop { key, value } = &self.tokens[self.pos] {
                if key == "name" {
                    name = Some(value.clone());
                } else {
                    element = element.prop(key, value.clone());
                }
                self.pos += 1;
            } else {
                break;
            }
        }
        if let Some(n) = &name {
            element.name = Some(n.clone());
        }
        let idx = self.spec.push(element);
        if let Some(n) = name {
            self.names.insert(n, idx);
        }
        self.connect_into(idx);
        self.prev = Some((idx, None));
    }

    fn handle_pad_ref(&mut self, element: &str, pad: &str) {
        let src_pad = if pad.is_empty() {
            None
        } else {
            Some(pad.to_string())
        };
        if self.expect_link {
            self.expect_link = false;
            if let Some((from, from_pad)) = self.prev.take() {
                self.deferred_to
                    .push((from, from_pad, element.to_string(), None));
            }
            self.prev = None;
        } else if let Some(&idx) = self.names.get(element) {
            self.prev = Some((idx, src_pad));
        } else {
            panic!("chain-start pad-ref to undeclared element {element}");
        }
    }

    fn connect_into(&mut self, to: usize) {
        let was_link = self.expect_link;
        self.expect_link = false;
        if let Some((from, from_pad)) = self.prev.take() {
            if was_link {
                self.spec.link_pad(from, from_pad.as_deref(), to, None);
            }
        }
    }

    fn resolve_deferred(&mut self) {
        for (from, from_pad, name, to_pad) in std::mem::take(&mut self.deferred_to) {
            if let Some(&to) = self.names.get(&name) {
                self.spec
                    .link_pad(from, from_pad.as_deref(), to, to_pad.as_deref());
            }
        }
    }
}
