//! Draws the menu bar item on macOS: one icon per provider, coloured by heat,
//! with a small level mark under each.
//!
//! A template image takes the menu bar's colour but cannot hold orange or red,
//! and a plain bitmap holds colours but cannot follow a light or a dark bar. So
//! the item's image is a drawing handler: AppKit runs it whenever the image is
//! drawn, with the appearance of the place it is drawn in, and the colours inside
//! it are the system's dynamic ones. The menu bar turning light or dark between
//! two polls needs no new image.

use crate::glyph::{self, Seg};
use crate::summary::{Heat, Mark};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{NSAccessibility, NSBezierPath, NSColor, NSImage, NSStatusItem, NSWindingRule};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

/// Side of the square each provider shape is drawn in, in points.
pub const GLYPH: f64 = 15.0;
/// Space between two icons.
const GAP: f64 = 4.0;
/// The height of the whole image. The menu bar centres it.
pub const HEIGHT: f64 = 18.0;
/// The level mark under an icon.
const LEVEL: f64 = 2.0;
/// Where the level mark starts, counting down from the top of the image.
const LEVEL_TOP: f64 = HEIGHT - LEVEL;
/// How much of a colour the empty part of the level mark keeps.
const TRACK_ALPHA: f64 = 0.3;

/// The size of the image for `count` icons.
pub fn size(count: usize) -> NSSize {
    let count = count as f64;
    NSSize::new(count * GLYPH + (count - 1.0).max(0.0) * GAP, HEIGHT)
}

/// An image that draws `marks` in whatever appearance it is shown in.
pub fn image(marks: &[Mark]) -> Retained<NSImage> {
    let extent = size(marks.len());
    let marks = marks.to_vec();
    let handler = RcBlock::new(move |_: NSRect| {
        draw(&marks);
        Bool::YES
    });
    // Flipped: the origin is the top left, as in the SVG files.
    NSImage::imageWithSize_flipped_drawingHandler(extent, true, &handler)
}

/// Puts `marks` on the status item's button, with `words` for a screen reader.
/// The caller changes the tooltip afterwards, which also resizes the click area
/// to the new width of the button.
pub fn paint(item: Option<Retained<NSStatusItem>>, marks: &[Mark], words: &str) {
    let (Some(item), Some(mtm)) = (item, MainThreadMarker::new()) else {
        return;
    };
    let Some(button) = item.button(mtm) else {
        return;
    };
    button.setImage(Some(&image(marks)));
    button.setAccessibilityLabel(Some(&NSString::from_str(words)));
}

/// Gives the button's screen reader label alone, for the plain mark.
pub fn label(item: Option<Retained<NSStatusItem>>, words: &str) {
    let (Some(item), Some(mtm)) = (item, MainThreadMarker::new()) else {
        return;
    };
    if let Some(button) = item.button(mtm) {
        button.setAccessibilityLabel(Some(&NSString::from_str(words)));
    }
}

fn draw(marks: &[Mark]) {
    for (i, mark) in marks.iter().enumerate() {
        let x = i as f64 * (GLYPH + GAP);
        let tone = tone(mark.heat);
        tone.setFill();
        fill_shape(mark, x);
        draw_level(x, mark.used_pct, &tone);
    }
}

/// The colour of an icon: dynamic, so it follows the menu bar.
fn tone(heat: Heat) -> Retained<NSColor> {
    match heat {
        Heat::Fine => NSColor::labelColor(),
        Heat::Warm => NSColor::systemOrangeColor(),
        Heat::Hot => NSColor::systemRedColor(),
        Heat::Dim => NSColor::secondaryLabelColor(),
    }
}

fn fill_shape(mark: &Mark, x: f64) {
    let scale = GLYPH / glyph::BOX;
    let at = |(px, py): glyph::Point| NSPoint::new(x + px * scale, py * scale);
    let path = NSBezierPath::bezierPath();
    for seg in glyph::outline(mark.brand) {
        match *seg {
            Seg::Move(to) => path.moveToPoint(at(to)),
            Seg::Line(to) => path.lineToPoint(at(to)),
            Seg::Cubic(c1, c2, to) => {
                path.curveToPoint_controlPoint1_controlPoint2(at(to), at(c1), at(c2));
            }
            Seg::Close => path.closePath(),
        }
    }
    // All three shapes are written for the even-odd rule.
    path.setWindingRule(NSWindingRule::EvenOdd);
    path.fill();
}

/// A bar under the icon, filled from the left to the share used.
fn draw_level(x: f64, used_pct: Option<f64>, tone: &NSColor) {
    let bar = |width: f64| {
        let rect = NSRect::new(NSPoint::new(x, LEVEL_TOP), NSSize::new(width, LEVEL));
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, LEVEL / 2.0, LEVEL / 2.0)
    };
    tone.colorWithAlphaComponent(TRACK_ALPHA).setFill();
    bar(GLYPH).fill();

    let Some(used) = used_pct.filter(|pct| *pct > 0.0) else {
        return;
    };
    // Never narrower than the round end of the bar, so a little shows as a little.
    let width = (used.min(100.0) / 100.0 * GLYPH).max(LEVEL);
    tone.setFill();
    bar(width).fill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::{self, Brand, fixtures};
    use block2::RcBlock;
    use jiff::tz::TimeZone;
    use objc2::AllocAnyThread;
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSBitmapImageFileType,
        NSBitmapImageRep, NSCalibratedRGBColorSpace, NSGraphicsContext,
    };
    use objc2_foundation::NSDictionary;
    use std::ptr::null_mut;

    /// The height of the menu bar in the pictures, and the room either side.
    const BAR: f64 = 24.0;
    const SIDE: f64 = 8.0;
    /// Where the image starts: centred in the bar, as the menu bar does it.
    const TOP: f64 = (BAR - HEIGHT) / 2.0;

    /// A light and a dark menu bar, as they look over a plain wallpaper.
    const LIGHT: [f64; 3] = [236.0, 236.0, 238.0];
    const DARK: [f64; 3] = [42.0, 42.0, 46.0];

    /// The item as it looks in a menu bar of one appearance and one scale.
    struct Shot {
        rep: Retained<NSBitmapImageRep>,
        scale: usize,
        bar: [f64; 3],
    }

    fn shoot(marks: &[Mark], dark: bool, scale: usize) -> Shot {
        let width = size(marks.len()).width + 2.0 * SIDE;
        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                null_mut(),
                (width * scale as f64) as isize,
                (BAR * scale as f64) as isize,
                8,
                4,
                true,
                false,
                NSCalibratedRGBColorSpace,
                0,
                0,
            )
        }
        .expect("a bitmap");
        // Points, not pixels: the context then draws at `scale` pixels to the point.
        rep.setSize(NSSize::new(width, BAR));
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)
            .expect("a context for the bitmap");
        let name = unsafe {
            if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            }
        };
        let appearance = NSAppearance::appearanceNamed(name).expect("a system appearance");
        let bar = if dark { DARK } else { LIGHT };
        // A new image each time: one that has drawn already may keep what it drew.
        let item = image(marks);

        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        let paint = RcBlock::new(|| {
            NSColor::colorWithSRGBRed_green_blue_alpha(
                bar[0] / 255.0,
                bar[1] / 255.0,
                bar[2] / 255.0,
                1.0,
            )
            .setFill();
            NSBezierPath::fillRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, BAR)));
            let at = NSRect::new(NSPoint::new(SIDE, TOP), size(marks.len()));
            item.drawInRect(at);
        });
        appearance.performAsCurrentDrawingAppearance(&paint);
        NSGraphicsContext::restoreGraphicsState_class();
        Shot { rep, scale, bar }
    }

    impl Shot {
        /// The colour at a point, counting from the top left of the bar in points.
        fn at(&self, x: f64, y: f64) -> [f64; 3] {
            let (px, py) = (
                (x * self.scale as f64) as usize,
                (y * self.scale as f64) as usize,
            );
            let row = self.rep.bytesPerRow() as usize;
            let data = unsafe {
                std::slice::from_raw_parts(
                    self.rep.bitmapData(),
                    row * self.rep.pixelsHigh() as usize,
                )
            };
            let i = py * row + px * 4;
            [
                f64::from(data[i]),
                f64::from(data[i + 1]),
                f64::from(data[i + 2]),
            ]
        }

        /// Every pixel that is not the bar, as a point in the bar and its colour.
        fn ink(&self) -> Vec<(f64, f64, [f64; 3])> {
            let (w, h) = (
                self.rep.pixelsWide() as usize,
                self.rep.pixelsHigh() as usize,
            );
            let s = self.scale as f64;
            let mut out = Vec::new();
            for py in 0..h {
                for px in 0..w {
                    let at = self.at((px as f64 + 0.5) / s, (py as f64 + 0.5) / s);
                    if at.iter().zip(self.bar).any(|(a, b)| (a - b).abs() > 8.0) {
                        out.push(((px as f64 + 0.5) / s, (py as f64 + 0.5) / s, at));
                    }
                }
            }
            out
        }

        fn png(&self) -> Vec<u8> {
            let none = NSDictionary::new();
            unsafe {
                self.rep
                    .representationUsingType_properties(NSBitmapImageFileType::PNG, &none)
            }
            .expect("a PNG")
            .to_vec()
        }
    }

    fn luma([r, g, b]: [f64; 3]) -> f64 {
        0.299 * r + 0.587 * g + 0.114 * b
    }

    fn mark(brand: Brand, heat: Heat, used_pct: Option<f64>) -> Mark {
        Mark {
            brand,
            heat,
            used_pct,
        }
    }

    /// The darkest or lightest point of what was drawn, whichever shows most.
    fn strongest(shot: &Shot) -> [f64; 3] {
        shot.ink()
            .into_iter()
            .map(|(_, _, c)| c)
            .max_by(|a, b| {
                let away = |c: &[f64; 3]| (luma(*c) - luma(shot.bar)).abs();
                away(a).total_cmp(&away(b))
            })
            .expect("something drawn")
    }

    #[test]
    fn the_neutral_colour_follows_the_menu_bar() {
        let marks = [mark(Brand::Claude, Heat::Fine, Some(50.0))];
        let light = strongest(&shoot(&marks, false, 2));
        let dark = strongest(&shoot(&marks, true, 2));
        assert!(luma(light) < 80.0, "dark on a light bar, was {light:?}");
        assert!(luma(dark) > 190.0, "light on a dark bar, was {dark:?}");
    }

    #[test]
    fn warm_is_orange_and_hot_is_red_on_either_bar() {
        for dark in [false, true] {
            let warm = strongest(&shoot(
                &[mark(Brand::Codex, Heat::Warm, Some(50.0))],
                dark,
                2,
            ));
            assert!(
                warm[0] > 230.0 && (100.0..200.0).contains(&warm[1]) && warm[2] < 70.0,
                "orange (dark bar {dark}), was {warm:?}"
            );
            let hot = strongest(&shoot(
                &[mark(Brand::Codex, Heat::Hot, Some(50.0))],
                dark,
                2,
            ));
            assert!(
                hot[0] > 230.0 && hot[1] < 110.0 && hot[2] < 110.0,
                "red (dark bar {dark}), was {hot:?}"
            );
        }
    }

    #[test]
    fn a_dimmed_icon_is_fainter_than_a_fine_one() {
        let fine = strongest(&shoot(&[mark(Brand::Codex, Heat::Fine, None)], false, 2));
        let dim = strongest(&shoot(&[mark(Brand::Codex, Heat::Dim, None)], false, 2));
        assert!(luma(dim) > luma(fine) + 40.0, "{dim:?} against {fine:?}");
    }

    #[test]
    fn the_level_mark_is_filled_to_the_share_used() {
        let shot = shoot(&[mark(Brand::Claude, Heat::Fine, Some(50.0))], false, 2);
        let y = TOP + LEVEL_TOP + LEVEL / 2.0;
        let filled = luma(shot.at(SIDE + GLYPH * 0.25, y));
        let empty = luma(shot.at(SIDE + GLYPH * 0.75, y));
        let bar = luma(shot.bar);
        assert!(filled < 90.0, "the filled part is strong, was {filled}");
        assert!(
            empty < bar - 15.0 && empty > filled + 60.0,
            "the empty part is a faint track, was {empty} on {bar}"
        );

        let full = shoot(&[mark(Brand::Claude, Heat::Fine, Some(100.0))], false, 2);
        assert!(luma(full.at(SIDE + GLYPH * 0.9, y)) < 90.0);
        let none = shoot(&[mark(Brand::Claude, Heat::Fine, None)], false, 2);
        assert!(luma(none.at(SIDE + GLYPH * 0.25, y)) > filled + 60.0);
        // A hair of use still shows as a nub.
        let hair = shoot(&[mark(Brand::Claude, Heat::Fine, Some(1.0))], false, 2);
        assert!(luma(hair.at(SIDE + 1.0, y)) < 90.0);
        assert!(luma(hair.at(SIDE + GLYPH * 0.5, y)) > filled + 60.0);
    }

    #[test]
    fn every_icon_draws_inside_its_own_box() {
        let mut looks = Vec::new();
        for brand in Brand::ALL {
            let shot = shoot(&[mark(brand, Heat::Fine, Some(50.0))], false, 2);
            let ink = shot.ink();
            let shape: Vec<_> = ink
                .iter()
                .filter(|(_, y, _)| *y < TOP + GLYPH + 0.5)
                .collect();
            assert!(shape.len() > 100, "{brand:?} draws {} pixels", shape.len());
            for (x, y, _) in &ink {
                assert!(
                    (SIDE - 0.5..=SIDE + GLYPH + 0.5).contains(x)
                        && (TOP - 0.5..=TOP + HEIGHT + 0.5).contains(y),
                    "{brand:?} draws outside its box at ({x}, {y})"
                );
            }
            looks.push(shape.len());
        }
        assert!(
            looks[0] != looks[1] && looks[1] != looks[2],
            "the shapes differ: {looks:?}"
        );
    }

    #[test]
    fn the_icons_stand_side_by_side_in_order() {
        let marks = Brand::ALL.map(|brand| mark(brand, Heat::Fine, Some(50.0)));
        let shot = shoot(&marks, false, 2);
        let ink = shot.ink();
        for i in 0..3 {
            let left = SIDE + i as f64 * (GLYPH + GAP);
            assert!(
                ink.iter().any(|(x, _, _)| (left..left + GLYPH).contains(x)),
                "icon {i} is drawn"
            );
        }
        // Nothing in the gaps.
        for i in 0..2 {
            let gap = SIDE + GLYPH + i as f64 * (GLYPH + GAP);
            assert!(
                !ink.iter()
                    .any(|(x, _, _)| *x > gap + 0.5 && *x < gap + GAP - 0.5),
                "the gap after icon {i} is empty"
            );
        }
        assert_eq!(size(3).width, 3.0 * GLYPH + 2.0 * GAP);
        assert_eq!(size(1).width, GLYPH);
    }

    /// Cases for the pictures, each from a status as the app reads it.
    fn cases() -> Vec<(&'static str, Vec<Mark>)> {
        use fixtures::*;
        let zone = TimeZone::UTC;
        let marks = |res, forecasts: &[_]| summary::view(&Ok(res), forecasts, &zone).marks;
        let day = |claude: (f64, f64), codex: (f64, f64), agy: (f64, f64)| {
            status(vec![
                provider("claude", "fresh", vec![quota("weekly", claude.0, claude.1)]),
                provider("codex", "fresh", vec![quota("weekly", codex.0, codex.1)]),
                provider("antigravity", "fresh", vec![quota("gemini", agy.0, agy.1)]),
            ])
        };
        let (real, forecasts) = real_day();

        let mut hot = day((8.0, -24.0), (97.0, 20.0), (37.0, -18.0));
        hot.providers[1].quotas[0].stopped_until = Some(ts("2026-12-22T14:00:00Z"));
        let mut stale = day((8.0, -24.0), (54.0, -6.0), (37.0, -18.0));
        stale.providers[1].state = "stale".to_string();
        let mut two = day((8.0, -24.0), (54.0, 4.0), (37.0, -18.0));
        two.providers[2].state = "unavailable".to_string();

        vec![
            (
                "all fine",
                marks(day((8.0, -24.0), (54.0, -6.0), (37.0, -18.0)), &[]),
            ),
            ("codex warm (the real day)", marks(real, &forecasts)),
            ("one hot", marks(hot, &[])),
            ("one stale", marks(stale, &[])),
            ("only two providers", marks(two, &[])),
            (
                "nearly empty and full bars",
                marks(day((1.0, -30.0), (100.0, 40.0), (99.0, 3.0)), &[]),
            ),
            (
                "hot, warm, dim",
                vec![
                    mark(Brand::Claude, Heat::Hot, Some(88.0)),
                    mark(Brand::Codex, Heat::Warm, Some(62.0)),
                    mark(Brand::Antigravity, Heat::Dim, Some(37.0)),
                ],
            ),
        ]
    }

    /// Writes the pictures when `SWARMYARD_MENUBAR_SHOOT` names a folder.
    #[test]
    fn shoot_the_cases() {
        let Some(dir) = std::env::var_os("SWARMYARD_MENUBAR_SHOOT") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("a folder for the pictures");
        for (name, marks) in cases() {
            assert!(!marks.is_empty(), "{name} shows icons");
            let slug = name
                .split(" (")
                .next()
                .unwrap_or(name)
                .replace([' ', ','], "-");
            for scale in [1, 2] {
                for dark in [false, true] {
                    let shot = shoot(&marks, dark, scale);
                    let file = format!(
                        "{slug}-{}x-{}.png",
                        scale,
                        if dark { "dark" } else { "light" }
                    );
                    std::fs::write(dir.join(file), shot.png()).expect("a picture");
                }
            }
        }
    }
}
