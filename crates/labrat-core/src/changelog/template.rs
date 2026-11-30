//! `Gitlab::TemplateParser`: the changelog template language (`{{ a.b.0 }}`,
//! `{% if %}...{% else %}...{% end %}`, `{% each %}...{% end %}`, `\` escapes), parsed the way
//! its Parslet grammar does and evaluated on Ruby-like values.

/// A template value: what the Ruby hashes and arrays the template sees hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Nil,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<Val>),
    /// An insertion-ordered hash with string keys.
    Map(Vec<(String, Val)>),
}

impl Val {
    pub fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Ruby's `to_s`.
    pub fn to_s(&self) -> String {
        match self {
            Val::Nil => String::new(),
            Val::Str(s) => s.clone(),
            other => other.inspect(),
        }
    }

    /// Ruby 3.3's `inspect`.
    pub fn inspect(&self) -> String {
        match self {
            Val::Nil => "nil".into(),
            Val::Bool(b) => b.to_string(),
            Val::Int(i) => i.to_string(),
            Val::Str(s) => inspect_str(s),
            Val::List(l) => format!("[{}]", l.iter().map(Val::inspect).collect::<Vec<_>>().join(", ")),
            Val::Map(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}=>{}", inspect_str(k), v.inspect())).collect::<Vec<_>>().join(", ")),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Val::Nil | Val::Bool(false) => false,
            Val::Str(s) => !s.is_empty(),
            Val::List(l) => !l.is_empty(),
            Val::Map(m) => !m.is_empty(),
            _ => true,
        }
    }
}

fn inspect_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{1b}' => out.push_str("\\e"),
            '#' => out.push('#'),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[derive(Clone, Debug)]
enum Step {
    Ident(String),
    Index(usize),
}

#[derive(Clone, Debug)]
enum Node {
    Text(String),
    Var(Vec<Step>),
    If(Vec<Step>, Vec<Node>, Option<Vec<Node>>),
    Each(Vec<Step>, Vec<Node>),
}

/// A parsed template.
#[derive(Clone, Debug)]
pub struct Template(Vec<Node>);

/// `Parslet::ParseFailed` for the root rule: the repetition stopped before the end.
#[derive(Debug)]
pub struct ParseError {
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Extra input after last repetition at line {} char {}.", self.line, self.column)
    }
}

struct P<'a> {
    s: &'a [u8],
}

impl P<'_> {
    fn at(&self, i: usize, lit: &str) -> bool {
        self.s[i..].starts_with(lit.as_bytes())
    }

    fn ws(&self, mut i: usize) -> usize {
        while i < self.s.len() && (self.s[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        i
    }

    /// `selector`: whitespace, steps joined by `.`, whitespace.
    fn selector(&self, i: usize) -> Option<(Vec<Step>, usize)> {
        let mut i = self.ws(i);
        let mut steps = vec![];
        loop {
            let start = i;
            if i < self.s.len() && (self.s[i].is_ascii_alphabetic() || self.s[i] == b'_') {
                while i < self.s.len() && (self.s[i].is_ascii_alphabetic() || self.s[i] == b'_') {
                    i += 1;
                }
                steps.push(Step::Ident(String::from_utf8_lossy(&self.s[start..i]).into_owned()));
            } else if i < self.s.len() && self.s[i].is_ascii_digit() {
                while i < self.s.len() && self.s[i].is_ascii_digit() && i - start < 10 {
                    i += 1;
                }
                steps.push(Step::Index(std::str::from_utf8(&self.s[start..i]).unwrap().parse().unwrap_or(usize::MAX)));
            } else if steps.is_empty() {
                return None;
            } else {
                // A `.` not followed by a step isn't part of the selector.
                return Some((steps, self.ws(i - 1)));
            }
            if i < self.s.len() && self.s[i] == b'.' {
                i += 1;
                continue;
            }
            return Some((steps, self.ws(i)));
        }
    }

    fn expr_open(&self, i: usize) -> Option<usize> {
        self.at(i, "{%").then(|| self.ws(i + 2))
    }

    fn expr_close(&self, i: usize) -> Option<usize> {
        let i = self.ws(i);
        if !self.at(i, "%}") {
            return None;
        }
        let i = i + 2;
        Some(if self.at(i, "\n") { i + 1 } else { i })
    }

    fn tag(&self, i: usize, word: &str) -> Option<usize> {
        let i = self.expr_open(i)?;
        if !self.at(i, word) {
            return None;
        }
        self.expr_close(i + word.len())
    }

    /// `exprs`: as many expressions as match, and where they stop.
    fn exprs(&self, mut i: usize) -> (Vec<Node>, usize) {
        let mut out = vec![];
        while i < self.s.len() {
            match self.expr(i) {
                Some((node, j)) if j > i => {
                    if let Some(n) = node {
                        out.push(n);
                    }
                    i = j;
                }
                _ => break,
            }
        }
        (out, i)
    }

    fn expr(&self, i: usize) -> Option<(Option<Node>, usize)> {
        if let Some(r) = self.variable(i) {
            return Some(r);
        }
        if let Some(r) = self.if_expr(i) {
            return Some(r);
        }
        if let Some(r) = self.each_expr(i) {
            return Some(r);
        }
        if self.at(i, "\\\n") {
            return Some((None, i + 2));
        }
        if self.at(i, "\\")
            && let Some(j) = self.chars(i + 1)
        {
            return Some((Some(Node::Text(String::from_utf8_lossy(&self.s[i..j]).into_owned())), j));
        }
        if let Some(j) = self.chars(i) {
            return Some((Some(Node::Text(String::from_utf8_lossy(&self.s[i..j]).into_owned())), j));
        }
        if self.at(i, "\n") {
            return Some((Some(Node::Text("\n".into())), i + 1));
        }
        None
    }

    /// `chars`: runs of anything but `{`, `\` and newlines, and lone `{`s.
    fn chars(&self, mut i: usize) -> Option<usize> {
        let start = i;
        while i < self.s.len() {
            let c = self.s[i];
            if c == b'{' {
                if self.at(i + 1, "{") || self.at(i + 1, "%") {
                    break;
                }
                i += 1;
            } else if c == b'\\' || c == b'\n' {
                break;
            } else {
                i += 1;
            }
        }
        (i > start).then_some(i)
    }

    fn variable(&self, i: usize) -> Option<(Option<Node>, usize)> {
        if !self.at(i, "{{") {
            return None;
        }
        let mut j = i;
        while j < self.s.len() && self.s[j] == b'{' {
            j += 1;
        }
        let (steps, mut j) = self.selector(j)?;
        if !self.at(j, "}}") {
            return None;
        }
        while j < self.s.len() && self.s[j] == b'}' {
            j += 1;
        }
        Some((Some(Node::Var(steps)), j))
    }

    fn keyword_selector(&self, i: usize, word: &str) -> Option<(Vec<Step>, usize)> {
        let i = self.expr_open(i)?;
        if !self.at(i, word) {
            return None;
        }
        let mut j = i + word.len();
        let k = j;
        while j < self.s.len() && (self.s[j] == b' ' || self.s[j] == b'\t') {
            j += 1;
        }
        if j == k {
            return None;
        }
        let (steps, j) = self.selector(j)?;
        Some((steps, self.expr_close(j)?))
    }

    fn if_expr(&self, i: usize) -> Option<(Option<Node>, usize)> {
        let (cond, j) = self.keyword_selector(i, "if")?;
        let (yes, j) = self.exprs(j);
        let (no, j) = match self.tag(j, "else") {
            Some(k) => {
                let (no, k) = self.exprs(k);
                (Some(no), k)
            }
            None => (None, j),
        };
        let j = self.tag(j, "end")?;
        Some((Some(Node::If(cond, yes, no)), j))
    }

    fn each_expr(&self, i: usize) -> Option<(Option<Node>, usize)> {
        let (coll, j) = self.keyword_selector(i, "each")?;
        let (body, j) = self.exprs(j);
        let j = self.tag(j, "end")?;
        Some((Some(Node::Each(coll, body)), j))
    }
}

impl Template {
    pub fn parse(text: &str) -> Result<Template, ParseError> {
        let p = P { s: text.as_bytes() };
        let (nodes, end) = p.exprs(0);
        if end < p.s.len() {
            let before = &text[..end];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            return Err(ParseError { line, column });
        }
        Ok(Template(nodes))
    }

    /// Evaluates the template; `Err` when loops nest more than four deep.
    pub fn evaluate(&self, data: &Val) -> Result<String, String> {
        let mut loops = 0;
        eval_all(&self.0, data, &mut loops)
    }
}

const MAX_LOOPS: usize = 4;

fn select(steps: &[Step], data: &Val) -> Val {
    let mut cur = data.clone();
    for s in steps {
        cur = match (s, &cur) {
            (_, Val::Nil) => return Val::Nil,
            (Step::Ident(n), _) if n == "it" => cur.clone(),
            (Step::Ident(n), Val::Map(_)) => cur.get(n).cloned().unwrap_or(Val::Nil),
            (Step::Index(i), Val::List(l)) => l.get(*i).cloned().unwrap_or(Val::Nil),
            _ => Val::Nil,
        };
    }
    cur
}

fn eval_all(nodes: &[Node], data: &Val, loops: &mut usize) -> Result<String, String> {
    let mut out = String::new();
    for n in nodes {
        match n {
            Node::Text(t) => out.push_str(t),
            Node::Var(s) => out.push_str(&select(s, data).to_s()),
            Node::If(c, yes, no) => {
                if select(c, data).truthy() {
                    out.push_str(&eval_all(yes, data, loops)?);
                } else if let Some(no) = no {
                    out.push_str(&eval_all(no, data, loops)?);
                }
            }
            Node::Each(c, body) => {
                let items: Vec<Val> = match select(c, data) {
                    Val::List(l) => l,
                    // `Hash#each` yields `[key, value]` pairs.
                    Val::Map(m) => m.into_iter().map(|(k, v)| Val::List(vec![Val::Str(k), v])).collect(),
                    _ => continue,
                };
                if *loops == MAX_LOOPS {
                    return Err(format!("You can only nest up to {MAX_LOOPS} loops"));
                }
                *loops += 1;
                for item in &items {
                    out.push_str(&eval_all(body, item, loops)?);
                }
                *loops -= 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_shape() {
        let t = Template::parse("{% if a %}\nyes {{ a.0 }}\\\n!{% else %}\nno\n{% end %}\n").unwrap();
        let data = Val::Map(vec![("a".into(), Val::List(vec![Val::Str("x".into())]))]);
        assert_eq!(t.evaluate(&data).unwrap(), "yes x!");
        assert_eq!(t.evaluate(&Val::Map(vec![])).unwrap(), "no\n");
    }

    #[test]
    fn errors() {
        assert_eq!(Template::parse("ab\n{% if x %}open").unwrap_err().to_string(), "Extra input after last repetition at line 2 char 1.");
        assert_eq!(Val::Map(vec![("a".into(), Val::Bool(true))]).to_s(), "{\"a\"=>true}");
    }
}
