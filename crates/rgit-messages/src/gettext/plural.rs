// SPDX-License-Identifier: MIT
//! The `Plural-Forms` header of a catalog (GNU gettext manual, "Additional
//! functions for plural forms"): `nplurals=N; plural=EXPRESSION;`, where
//! the expression is a C expression over the unsigned number `n` with the
//! operators `?:`, `||`, `&&`, `==`, `!=`, `<`, `>`, `<=`, `>=`, `+`, `-`,
//! `*`, `/`, `%`, `!` and parentheses. Its value is the index of the plural
//! form to use.

/// A parsed `Plural-Forms` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plural {
    nplurals: u64,
    expr: Expr,
}

impl Default for Plural {
    /// Germanic plural: `nplurals=2; plural=n != 1;` (the rule of a
    /// catalog without the header).
    fn default() -> Self {
        Plural {
            nplurals: 2,
            expr: Expr::Binary(Op::Ne, Box::new(Expr::N), Box::new(Expr::Num(1))),
        }
    }
}

impl Plural {
    /// Parses the value of the header field; `None` when it is malformed.
    #[must_use]
    pub fn from_header(value: &str) -> Option<Plural> {
        let mut nplurals = None;
        let mut expr = None;
        for part in value.split(';') {
            let Some((name, v)) = part.split_once('=') else {
                continue;
            };
            match name.trim() {
                "nplurals" => nplurals = v.trim().parse::<u64>().ok(),
                "plural" => expr = Some(parse(v)?),
                _ => {}
            }
        }
        let nplurals = nplurals.filter(|&n| n > 0)?;
        Some(Plural {
            nplurals,
            expr: expr?,
        })
    }

    /// The index of the plural form for `n`; out-of-range results and
    /// divisions by zero choose form 0.
    #[must_use]
    pub fn index(&self, n: u64) -> usize {
        match self.expr.eval(n) {
            Some(i) if i < self.nplurals => usize::try_from(i).unwrap_or(0),
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    N,
    Num(u64),
    Not(Box<Expr>),
    Binary(Op, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
}

impl Expr {
    fn eval(&self, n: u64) -> Option<u64> {
        let b = |v: bool| u64::from(v);
        Some(match self {
            Expr::N => n,
            Expr::Num(v) => *v,
            Expr::Not(e) => b(e.eval(n)? == 0),
            Expr::Cond(c, t, f) => {
                if c.eval(n)? != 0 {
                    t.eval(n)?
                } else {
                    f.eval(n)?
                }
            }
            Expr::Binary(Op::Or, l, r) => b(l.eval(n)? != 0 || r.eval(n)? != 0),
            Expr::Binary(Op::And, l, r) => b(l.eval(n)? != 0 && r.eval(n)? != 0),
            Expr::Binary(op, l, r) => {
                let (l, r) = (l.eval(n)?, r.eval(n)?);
                match op {
                    Op::Eq => b(l == r),
                    Op::Ne => b(l != r),
                    Op::Lt => b(l < r),
                    Op::Gt => b(l > r),
                    Op::Le => b(l <= r),
                    Op::Ge => b(l >= r),
                    Op::Add => l.wrapping_add(r),
                    Op::Sub => l.wrapping_sub(r),
                    Op::Mul => l.wrapping_mul(r),
                    Op::Div => l.checked_div(r)?,
                    Op::Rem => l.checked_rem(r)?,
                    Op::Or | Op::And => unreachable!("handled above"),
                }
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    N,
    Num(u64),
    Op(Op),
    Not,
    Question,
    Colon,
    Open,
    Close,
}

fn tokenize(s: &str) -> Option<Vec<Tok>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        let (tok, len) = match c {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                continue;
            }
            b'0'..=b'9' => {
                let end = b[i..]
                    .iter()
                    .position(|c| !c.is_ascii_digit())
                    .map_or(b.len(), |p| i + p);
                (Tok::Num(s[i..end].parse().ok()?), end - i)
            }
            b'n' => (Tok::N, 1),
            b'(' => (Tok::Open, 1),
            b')' => (Tok::Close, 1),
            b'?' => (Tok::Question, 1),
            b':' => (Tok::Colon, 1),
            b'+' => (Tok::Op(Op::Add), 1),
            b'-' => (Tok::Op(Op::Sub), 1),
            b'*' => (Tok::Op(Op::Mul), 1),
            b'/' => (Tok::Op(Op::Div), 1),
            b'%' => (Tok::Op(Op::Rem), 1),
            b'|' if next == Some(b'|') => (Tok::Op(Op::Or), 2),
            b'&' if next == Some(b'&') => (Tok::Op(Op::And), 2),
            b'=' if next == Some(b'=') => (Tok::Op(Op::Eq), 2),
            b'!' if next == Some(b'=') => (Tok::Op(Op::Ne), 2),
            b'!' => (Tok::Not, 1),
            b'<' if next == Some(b'=') => (Tok::Op(Op::Le), 2),
            b'>' if next == Some(b'=') => (Tok::Op(Op::Ge), 2),
            b'<' => (Tok::Op(Op::Lt), 1),
            b'>' => (Tok::Op(Op::Gt), 1),
            _ => return None,
        };
        out.push(tok);
        i += len;
    }
    Some(out)
}

/// Binding strength of a binary operator (higher binds tighter).
fn strength(op: Op) -> u8 {
    match op {
        Op::Or => 1,
        Op::And => 2,
        Op::Eq | Op::Ne => 3,
        Op::Lt | Op::Gt | Op::Le | Op::Ge => 4,
        Op::Add | Op::Sub => 5,
        Op::Mul | Op::Div | Op::Rem => 6,
    }
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<Tok> {
        self.toks.get(self.pos).copied()
    }

    fn eat(&mut self, t: Tok) -> Option<()> {
        (self.peek() == Some(t)).then(|| self.pos += 1)
    }

    /// `binary ? cond : cond` (right associative).
    fn cond(&mut self) -> Option<Expr> {
        let c = self.binary(1)?;
        if self.eat(Tok::Question).is_none() {
            return Some(c);
        }
        let t = self.cond()?;
        self.eat(Tok::Colon)?;
        let f = self.cond()?;
        Some(Expr::Cond(Box::new(c), Box::new(t), Box::new(f)))
    }

    /// Left-associative binary operators of at least strength `min`.
    fn binary(&mut self, min: u8) -> Option<Expr> {
        let mut lhs = self.unary()?;
        while let Some(Tok::Op(op)) = self.peek() {
            let s = strength(op);
            if s < min {
                break;
            }
            self.pos += 1;
            let rhs = self.binary(s + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Some(lhs)
    }

    fn unary(&mut self) -> Option<Expr> {
        let tok = self.peek()?;
        self.pos += 1;
        match tok {
            Tok::Not => Some(Expr::Not(Box::new(self.unary()?))),
            Tok::N => Some(Expr::N),
            Tok::Num(v) => Some(Expr::Num(v)),
            Tok::Open => {
                let e = self.cond()?;
                self.eat(Tok::Close)?;
                Some(e)
            }
            _ => None,
        }
    }
}

fn parse(s: &str) -> Option<Expr> {
    let mut p = Parser {
        toks: tokenize(s)?,
        pos: 0,
    };
    let e = p.cond()?;
    (p.pos == p.toks.len()).then_some(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forms(header: &str, ns: &[u64]) -> Vec<usize> {
        let p = Plural::from_header(header).unwrap();
        ns.iter().map(|&n| p.index(n)).collect()
    }

    #[test]
    fn germanic() {
        assert_eq!(
            forms("nplurals=2; plural=(n != 1);", &[0, 1, 2, 5]),
            [1, 0, 1, 1]
        );
        assert_eq!(Plural::default().index(1), 0);
        assert_eq!(Plural::default().index(7), 1);
    }

    #[test]
    fn single_form() {
        assert_eq!(forms("nplurals=1; plural=0;", &[0, 1, 2]), [0, 0, 0]);
    }

    #[test]
    fn slavic_three_forms() {
        let h = "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);";
        assert_eq!(
            forms(h, &[1, 2, 5, 11, 21, 22, 25, 112]),
            [0, 1, 2, 2, 0, 1, 2, 2]
        );
    }

    #[test]
    fn icelandic() {
        let h = "nplurals=2; plural=(n % 10 != 1 || n % 100 == 11);";
        assert_eq!(forms(h, &[1, 11, 21, 3]), [0, 1, 0, 1]);
    }

    #[test]
    fn arithmetic_and_not() {
        assert_eq!(
            forms("nplurals=4; plural=!(n-1) + 2*(n>5);", &[1, 2, 6]),
            [1, 0, 2]
        );
    }

    #[test]
    fn malformed_and_out_of_range() {
        assert!(Plural::from_header("nplurals=2; plural=n !== 1;").is_none());
        assert!(Plural::from_header("nplurals=2; plural=(n;").is_none());
        assert!(Plural::from_header("plural=n;").is_none());
        assert_eq!(forms("nplurals=2; plural=n;", &[5]), [0]);
        assert_eq!(forms("nplurals=2; plural=1/(n-1);", &[1]), [0]);
    }
}
