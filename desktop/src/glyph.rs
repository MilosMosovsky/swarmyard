//! The provider shapes, read from the same SVG files the popup shows.
//!
//! `dist/*.svg` owns the shapes. This module turns each file's one path into
//! moves, lines and cubic curves in the file's 24 by 24 box, so the menu bar can
//! fill them with its own colours. All files fill with the even-odd rule.

use crate::summary::Brand;
use std::sync::LazyLock;

/// The side of the square every shape is drawn in.
pub const BOX: f64 = 24.0;

pub type Point = (f64, f64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seg {
    Move(Point),
    Line(Point),
    Cubic(Point, Point, Point),
    Close,
}

/// The outline of one provider's shape.
pub fn outline(brand: Brand) -> &'static [Seg] {
    static CLAUDE: LazyLock<Vec<Seg>> =
        LazyLock::new(|| from_svg(include_str!("../dist/claude.svg")));
    static CODEX: LazyLock<Vec<Seg>> =
        LazyLock::new(|| from_svg(include_str!("../dist/codex.svg")));
    static ANTIGRAVITY: LazyLock<Vec<Seg>> =
        LazyLock::new(|| from_svg(include_str!("../dist/antigravity.svg")));
    static GROK: LazyLock<Vec<Seg>> = LazyLock::new(|| from_svg(include_str!("../dist/grok.svg")));
    match brand {
        Brand::Grok => &GROK,
        Brand::Claude => &CLAUDE,
        Brand::Codex => &CODEX,
        Brand::Antigravity => &ANTIGRAVITY,
    }
}

/// The path of a one-path SVG file. The files are in the repository, so a file
/// that does not parse is a bug caught by the tests, not a state to handle.
fn from_svg(svg: &str) -> Vec<Seg> {
    let data = svg
        .split_once(" d=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(data, _)| data)
        .expect("an SVG with one path");
    parse(data).expect("path data that parses")
}

/// Path data to segments. Every command of the SVG path grammar is understood;
/// arcs become cubic curves.
pub fn parse(data: &str) -> Result<Vec<Seg>, String> {
    let mut p = Parser {
        chars: data.as_bytes(),
        at: 0,
    };
    let mut out = Vec::new();
    let mut cur = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    // The control point `S` and `T` mirror, when the command before was a curve.
    let mut last_cubic: Option<Point> = None;
    let mut last_quad: Option<Point> = None;
    let mut command = None;

    loop {
        p.skip_separators();
        let Some(next) = p.peek() else { break };
        if next.is_ascii_alphabetic() {
            command = Some(next);
            p.at += 1;
        } else if command.is_none() {
            return Err(format!("number before any command at {}", p.at));
        }
        let cmd = command.expect("a command");
        let relative = cmd.is_ascii_lowercase();
        let base = if relative { cur } else { (0.0, 0.0) };
        let mut cubic = None;
        let mut quad = None;
        match cmd.to_ascii_uppercase() {
            'Z' => {
                out.push(Seg::Close);
                cur = start;
                // Numbers after `z` would have no command to repeat.
                command = None;
            }
            'M' => {
                let to = p.point(base)?;
                out.push(Seg::Move(to));
                cur = to;
                start = to;
                // Further pairs after a move are lines.
                command = Some(if relative { 'l' } else { 'L' });
            }
            'L' => {
                cur = p.point(base)?;
                out.push(Seg::Line(cur));
            }
            'H' => {
                let x = p.number()? + if relative { cur.0 } else { 0.0 };
                cur = (x, cur.1);
                out.push(Seg::Line(cur));
            }
            'V' => {
                let y = p.number()? + if relative { cur.1 } else { 0.0 };
                cur = (cur.0, y);
                out.push(Seg::Line(cur));
            }
            'C' => {
                let c1 = p.point(base)?;
                let c2 = p.point(base)?;
                let to = p.point(base)?;
                out.push(Seg::Cubic(c1, c2, to));
                cubic = Some(c2);
                cur = to;
            }
            'S' => {
                let c1 = reflect(last_cubic, cur);
                let c2 = p.point(base)?;
                let to = p.point(base)?;
                out.push(Seg::Cubic(c1, c2, to));
                cubic = Some(c2);
                cur = to;
            }
            'Q' => {
                let c = p.point(base)?;
                let to = p.point(base)?;
                out.push(quadratic(cur, c, to));
                quad = Some(c);
                cur = to;
            }
            'T' => {
                let c = reflect(last_quad, cur);
                let to = p.point(base)?;
                out.push(quadratic(cur, c, to));
                quad = Some(c);
                cur = to;
            }
            'A' => {
                let rx = p.number()?;
                let ry = p.number()?;
                let turn = p.number()?;
                let large = p.flag()?;
                let sweep = p.flag()?;
                let to = p.point(base)?;
                out.extend(arc(cur, rx, ry, turn, large, sweep, to));
                cur = to;
            }
            other => return Err(format!("unknown command {other}")),
        }
        last_cubic = cubic;
        last_quad = quad;
    }
    Ok(out)
}

struct Parser<'a> {
    chars: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).map(|&b| b as char)
    }

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r' | ',')) {
            self.at += 1;
        }
    }

    /// A number. Numbers may run together: `1.5.5` is 1.5 and .5, and `3-2` is
    /// 3 and -2.
    fn number(&mut self) -> Result<f64, String> {
        self.skip_separators();
        let start = self.at;
        if matches!(self.peek(), Some('+' | '-')) {
            self.at += 1;
        }
        self.digits();
        if self.peek() == Some('.') {
            self.at += 1;
            self.digits();
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.at += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.at += 1;
            }
            self.digits();
        }
        std::str::from_utf8(&self.chars[start..self.at])
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| format!("number expected at {start}"))
    }

    fn digits(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
    }

    /// An arc flag: one digit, which may be followed at once by the next number.
    fn flag(&mut self) -> Result<bool, String> {
        self.skip_separators();
        let flag = match self.peek() {
            Some('0') => false,
            Some('1') => true,
            _ => return Err(format!("arc flag expected at {}", self.at)),
        };
        self.at += 1;
        Ok(flag)
    }

    fn point(&mut self, base: Point) -> Result<Point, String> {
        Ok((self.number()? + base.0, self.number()? + base.1))
    }
}

/// The mirror of the last control point around the current point.
fn reflect(control: Option<Point>, cur: Point) -> Point {
    control.map_or(cur, |c| (2.0 * cur.0 - c.0, 2.0 * cur.1 - c.1))
}

fn quadratic(from: Point, c: Point, to: Point) -> Seg {
    let third = |a: Point, b: Point| (a.0 + 2.0 / 3.0 * (b.0 - a.0), a.1 + 2.0 / 3.0 * (b.1 - a.1));
    Seg::Cubic(third(from, c), third(to, c), to)
}

/// An elliptical arc as cubic curves, by the endpoint-to-centre conversion of
/// the SVG specification.
fn arc(
    from: Point,
    rx: f64,
    ry: f64,
    turn_degrees: f64,
    large: bool,
    sweep: bool,
    to: Point,
) -> Vec<Seg> {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if from == to {
        return Vec::new();
    }
    if rx == 0.0 || ry == 0.0 {
        return vec![Seg::Line(to)];
    }
    let (sin, cos) = turn_degrees.to_radians().sin_cos();
    let (dx, dy) = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let (x1, y1) = (cos * dx + sin * dy, -sin * dx + cos * dy);
    let too_small = x1 * x1 / (rx * rx) + y1 * y1 / (ry * ry);
    if too_small > 1.0 {
        rx *= too_small.sqrt();
        ry *= too_small.sqrt();
    }
    let numerator = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let sign = if large == sweep { -1.0 } else { 1.0 };
    let k = sign * (numerator / denominator).max(0.0).sqrt();
    let (cx1, cy1) = (k * rx * y1 / ry, -k * ry * x1 / rx);
    let centre = (
        cos * cx1 - sin * cy1 + (from.0 + to.0) / 2.0,
        sin * cx1 + cos * cy1 + (from.1 + to.1) / 2.0,
    );
    let angle = |u: Point, v: Point| (u.0 * v.1 - u.1 * v.0).atan2(u.0 * v.0 + u.1 * v.1);
    let u = ((x1 - cx1) / rx, (y1 - cy1) / ry);
    let v = ((-x1 - cx1) / rx, (-y1 - cy1) / ry);
    let theta = angle((1.0, 0.0), u);
    let mut sweep_angle = angle(u, v);
    if !sweep && sweep_angle > 0.0 {
        sweep_angle -= std::f64::consts::TAU;
    } else if sweep && sweep_angle < 0.0 {
        sweep_angle += std::f64::consts::TAU;
    }

    let pieces = (sweep_angle.abs() / std::f64::consts::FRAC_PI_2)
        .ceil()
        .max(1.0);
    let step = sweep_angle / pieces;
    let handle = 4.0 / 3.0 * (step / 4.0).tan();
    let place = |x: f64, y: f64| {
        (
            cos * rx * x - sin * ry * y + centre.0,
            sin * rx * x + cos * ry * y + centre.1,
        )
    };
    (0..pieces as usize)
        .map(|i| {
            let a = theta + step * i as f64;
            let b = a + step;
            let (sa, ca) = a.sin_cos();
            let (sb, cb) = b.sin_cos();
            Seg::Cubic(
                place(ca - handle * sa, sa + handle * ca),
                place(cb + handle * sb, sb - handle * cb),
                if i + 1 == pieces as usize {
                    to
                } else {
                    place(cb, sb)
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRANDS: [Brand; Brand::ALL.len()] = Brand::ALL;

    /// Closed polygons, the curves cut into short straight pieces.
    fn polygons(segs: &[Seg]) -> Vec<Vec<Point>> {
        let mut out: Vec<Vec<Point>> = Vec::new();
        let mut cur = (0.0, 0.0);
        for seg in segs {
            match *seg {
                Seg::Move(to) => {
                    out.push(vec![to]);
                    cur = to;
                }
                Seg::Line(to) => {
                    out.last_mut().expect("a move first").push(to);
                    cur = to;
                }
                Seg::Cubic(c1, c2, to) => {
                    let poly = out.last_mut().expect("a move first");
                    for i in 1..=16 {
                        let t = f64::from(i) / 16.0;
                        let u = 1.0 - t;
                        let mix = |f: fn(Point) -> f64| {
                            u * u * u * f(cur)
                                + 3.0 * u * u * t * f(c1)
                                + 3.0 * u * t * t * f(c2)
                                + t * t * t * f(to)
                        };
                        poly.push((mix(|p| p.0), mix(|p| p.1)));
                    }
                    cur = to;
                }
                Seg::Close => {}
            }
        }
        out
    }

    /// Whether a point is inside, by the even-odd rule the files ask for.
    fn inside(polys: &[Vec<Point>], x: f64, y: f64) -> bool {
        let mut crossings = 0;
        for poly in polys {
            for (i, &(x1, y1)) in poly.iter().enumerate() {
                let (x2, y2) = poly[(i + 1) % poly.len()];
                if (y1 > y) != (y2 > y) && x < x1 + (y - y1) / (y2 - y1) * (x2 - x1) {
                    crossings += 1;
                }
            }
        }
        crossings % 2 == 1
    }

    #[test]
    fn every_shape_fills_part_of_its_box_and_stays_in_it() {
        for brand in BRANDS {
            let polys = polygons(outline(brand));
            let points = polys.iter().flatten();
            let (mut lo, mut hi) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
            for &(x, y) in points {
                lo = (lo.0.min(x), lo.1.min(y));
                hi = (hi.0.max(x), hi.1.max(y));
            }
            let margin = 0.05;
            assert!(
                lo.0 >= -margin && lo.1 >= -margin && hi.0 <= BOX + margin && hi.1 <= BOX + margin,
                "{brand:?} leaves its box: {lo:?} {hi:?}"
            );
            // The shape reaches most of the way across, or it would look small.
            assert!(
                hi.0 - lo.0 > 0.85 * BOX,
                "{brand:?} is narrow: {lo:?} {hi:?}"
            );
            assert!(
                hi.1 - lo.1 > 0.85 * BOX,
                "{brand:?} is short: {lo:?} {hi:?}"
            );

            let samples = 96;
            let mut filled = 0;
            for row in 0..samples {
                for col in 0..samples {
                    let x = (f64::from(col) + 0.5) / f64::from(samples) * BOX;
                    let y = (f64::from(row) + 0.5) / f64::from(samples) * BOX;
                    filled += i32::from(inside(&polys, x, y));
                }
            }
            let share = f64::from(filled) / f64::from(samples * samples);
            assert!(
                (0.15..0.85).contains(&share),
                "{brand:?} fills {share:.2} of its box"
            );
        }
    }

    #[test]
    fn the_even_odd_knot_has_its_holes() {
        // The Codex shape is a knot with a hole in the middle: by the nonzero
        // rule it would be solid.
        let polys = polygons(outline(Brand::Codex));
        assert!(
            !inside(&polys, 12.0, 11.9),
            "the centre of the knot is open"
        );
        assert!(inside(&polys, 11.0, 4.3), "a petal of the knot is filled");
    }

    #[test]
    fn the_files_are_24_units_wide() {
        for file in [
            include_str!("../dist/claude.svg"),
            include_str!("../dist/codex.svg"),
            include_str!("../dist/antigravity.svg"),
            include_str!("../dist/grok.svg"),
        ] {
            assert!(file.contains("viewBox=\"0 0 24 24\""));
            assert!(file.contains("fill-rule=\"evenodd\""));
        }
    }

    #[test]
    fn numbers_may_run_together() {
        let segs = parse("M1.5.5l-2-3").expect("parses");
        assert_eq!(segs, vec![Seg::Move((1.5, 0.5)), Seg::Line((-0.5, -2.5))]);
    }

    #[test]
    fn arc_flags_need_no_separator() {
        // A quarter circle written with its flags glued to the numbers.
        let segs = parse("M0 0a5 5 0 014.21 6.327").expect("parses");
        assert!(matches!(segs.last(), Some(Seg::Cubic(_, _, to)) if (to.0 - 4.21).abs() < 1e-9));
    }

    #[test]
    fn a_half_circle_arc_is_close_to_a_circle() {
        let segs = parse("M0 0A5 5 0 0 1 10 0").expect("parses");
        let polys = polygons(&segs);
        for &(x, y) in &polys[0] {
            let radius = (x - 5.0).hypot(y);
            assert!(
                (radius - 5.0).abs() < 0.01,
                "({x}, {y}) is {radius} from the centre"
            );
        }
        // Sweep flag 1 turns clockwise on screen: the arc passes above y = 0.
        assert!(polys[0].iter().any(|&(_, y)| y < -4.9));
    }

    #[test]
    fn implicit_repeats_and_relative_commands_after_close() {
        let segs = parse("M0 0h2v2H0zm1 1l1 0 1 1").expect("parses");
        assert_eq!(
            segs,
            vec![
                Seg::Move((0.0, 0.0)),
                Seg::Line((2.0, 0.0)),
                Seg::Line((2.0, 2.0)),
                Seg::Line((0.0, 2.0)),
                Seg::Close,
                Seg::Move((1.0, 1.0)),
                Seg::Line((2.0, 1.0)),
                Seg::Line((3.0, 2.0)),
            ]
        );
    }

    #[test]
    fn bad_data_is_an_error() {
        assert!(parse("1 2").is_err());
        assert!(parse("M1").is_err());
        assert!(parse("M0 0X1").is_err());
    }
}
