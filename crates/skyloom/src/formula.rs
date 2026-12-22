//! Band arithmetic such as `(N-R)/(N+R)`.
use anyhow::{bail, ensure, Result};

#[derive(Debug, Clone)]
enum Op {
    Num(f32),
    Band(usize),
    Neg,
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Sqrt,
    Abs,
    Min,
    Max,
}

#[derive(Debug, Clone)]
pub struct Formula(Vec<Op>);

pub const PRESETS: &[(&str, &str, &str, bool)] = &[
    // name, expression, help, needs a band beyond red, green and blue
    ("NDVI", "(N-R)/(N+R)", "Plant vigour, the usual first choice", true),
    ("NDRE", "(N-E)/(N+E)", "Plant vigour in dense or mature crops", true),
    ("GNDVI", "(N-G)/(N+G)", "Chlorophyll content", true),
    ("SAVI", "1.5*(N-R)/(N+R+0.5)", "Plant vigour with bare soil showing", true),
    ("NDWI", "(G-N)/(G+N)", "Open water", true),
    ("VARI", "(G-R)/(G+R-B)", "Greenness from an ordinary camera", false),
    ("GLI", "(2*G-R-B)/(2*G+R+B)", "Greenness, less sensitive to light", false),
    ("EXG", "2*G-R-B", "Separates plants from soil", false),
    ("TGI", "G-0.39*R-0.61*B", "Leaf chlorophyll from an ordinary camera", false),
];

/// Letters for the bands of a file with `n` colour bands.
pub fn letters(n: usize) -> &'static str {
    match n {
        0..=3 => "RGB",
        4 => "RGBN",
        _ => "RGBEN",
    }
}

impl Formula {
    pub fn parse(s: &str, bands: usize) -> Result<Self> {
        ensure!(s.len() <= 300, "The formula is too long");
        let s = PRESETS.iter().find(|p| p.0.eq_ignore_ascii_case(s.trim())).map_or(s, |p| p.1);
        let mut p = Parser { s: s.bytes().filter(|b| !b.is_ascii_whitespace()).collect(), i: 0, out: vec![], names: letters(bands), depth: 0 };
        p.sum()?;
        ensure!(p.i == p.s.len(), "Unexpected '{}' in the formula", p.s[p.i] as char);
        Ok(Self(p.out))
    }

    pub fn eval(&self, px: &[f32]) -> f32 {
        let mut st = [0f32; 64];
        let mut n = 0;
        for op in &self.0 {
            let two = |st: &[f32; 64], n: usize| (st[n - 2], st[n - 1]);
            match op {
                Op::Num(v) => {
                    st[n] = *v;
                    n += 1;
                }
                Op::Band(b) => {
                    st[n] = px[*b];
                    n += 1;
                }
                Op::Neg => st[n - 1] = -st[n - 1],
                Op::Sqrt => st[n - 1] = st[n - 1].sqrt(),
                Op::Abs => st[n - 1] = st[n - 1].abs(),
                _ => {
                    let (a, b) = two(&st, n);
                    n -= 1;
                    st[n - 1] = match op {
                        Op::Add => a + b,
                        Op::Sub => a - b,
                        Op::Mul => a * b,
                        Op::Div => a / b,
                        Op::Pow => a.powf(b),
                        Op::Min => a.min(b),
                        _ => a.max(b),
                    };
                }
            }
        }
        if st[0].is_finite() { st[0] } else { f32::NAN }
    }
}

struct Parser {
    s: Vec<u8>,
    i: usize,
    out: Vec<Op>,
    names: &'static str,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> u8 {
        self.s.get(self.i).copied().unwrap_or(0)
    }
    fn eat(&mut self, c: u8) -> bool {
        let y = self.peek() == c;
        self.i += y as usize;
        y
    }
    fn sum(&mut self) -> Result<()> {
        self.depth += 1;
        ensure!(self.depth < 20, "The formula is nested too deeply");
        self.product()?;
        loop {
            let op = if self.eat(b'+') { Op::Add } else if self.eat(b'-') { Op::Sub } else { break };
            self.product()?;
            self.out.push(op);
        }
        self.depth -= 1;
        Ok(())
    }
    fn product(&mut self) -> Result<()> {
        self.power()?;
        loop {
            let op = if self.eat(b'*') { Op::Mul } else if self.eat(b'/') { Op::Div } else { break };
            self.power()?;
            self.out.push(op);
        }
        Ok(())
    }
    fn power(&mut self) -> Result<()> {
        if self.eat(b'-') {
            self.depth += 1;
            ensure!(self.depth < 20, "The formula is nested too deeply");
            self.power()?;
            self.depth -= 1;
            self.out.push(Op::Neg);
            return Ok(());
        }
        self.atom()?;
        if self.eat(b'^') {
            self.atom()?;
            self.out.push(Op::Pow);
        }
        Ok(())
    }
    fn atom(&mut self) -> Result<()> {
        if self.eat(b'(') {
            self.sum()?;
            ensure!(self.eat(b')'), "A bracket is not closed in the formula");
            return Ok(());
        }
        let st = self.i;
        while self.peek().is_ascii_digit() || self.peek() == b'.' {
            self.i += 1;
        }
        if self.i > st {
            let t = std::str::from_utf8(&self.s[st..self.i])?;
            self.out.push(Op::Num(t.parse().map_err(|_| anyhow::anyhow!("'{t}' is not a number"))?));
            return Ok(());
        }
        while self.peek().is_ascii_alphabetic() {
            self.i += 1;
        }
        let w = String::from_utf8_lossy(&self.s[st..self.i]).to_ascii_uppercase();
        match w.as_str() {
            "SQRT" | "ABS" => {
                ensure!(self.eat(b'('), "{w} needs brackets");
                self.sum()?;
                ensure!(self.eat(b')'), "A bracket is not closed in the formula");
                self.out.push(if w == "ABS" { Op::Abs } else { Op::Sqrt });
            }
            "MIN" | "MAX" => {
                ensure!(self.eat(b'('), "{w} needs brackets");
                self.sum()?;
                ensure!(self.eat(b','), "{w} needs two values");
                self.sum()?;
                ensure!(self.eat(b')'), "A bracket is not closed in the formula");
                self.out.push(if w == "MIN" { Op::Min } else { Op::Max });
            }
            _ if w.len() == 1 => match self.names.find(&w) {
                Some(b) => self.out.push(Op::Band(b)),
                None => bail!("This map has no band '{w}'. Available: {}", self.names),
            },
            "" => bail!("The formula is incomplete"),
            _ => bail!("Unknown name '{w}' in the formula"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evaluates() {
        let e = |s: &str, px: &[f32]| Formula::parse(s, 4).unwrap().eval(px);
        assert_eq!(e("(N-R)/(N+R)", &[1.0, 0.0, 0.0, 3.0]), 0.5);
        assert_eq!(e("ndvi", &[1.0, 0.0, 0.0, 3.0]), 0.5);
        assert_eq!(e("2+3*4^2-6/2", &[0.0; 4]), 47.0);
        assert_eq!(e("-(R-5)", &[2.0, 0.0, 0.0, 0.0]), 3.0);
        assert_eq!(e("max(R,G)+sqrt(16)", &[1.0, 2.0, 0.0, 0.0]), 6.0);
        assert!(e("R/B", &[1.0, 0.0, 0.0, 0.0]).is_nan());
        for bad in ["", "(R", "R+", "Q", "import os", "R R"] {
            assert!(Formula::parse(bad, 3).is_err(), "{bad}");
        }
        assert!(Formula::parse("(N-R)/(N+R)", 3).is_err());
        assert!(Formula::parse(&"(".repeat(200), 3).is_err());
    }
}
