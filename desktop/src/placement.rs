//! Where the popup goes: pure maths, no Tauri types.
//!
//! Everything here is in logical points (what CSS px are). The runtime reports
//! monitors and the tray item in physical pixels, scaled by the factor of the
//! screen each belongs to, so the one job of `locate` is to find that factor.

/// Width of the popup in logical points.
pub const WIDTH: f64 = 408.0;
/// Smallest and largest height the page may ask for.
pub const MIN_HEIGHT: f64 = 120.0;
pub const MAX_HEIGHT: f64 = 2000.0;
/// Space between the tray item and the popup.
const GAP: f64 = 4.0;
/// Space kept free at the edges of the screen.
const MARGIN: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Area {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// A monitor as the runtime reports it. Every number is in physical pixels,
/// i.e. logical points times this monitor's own `scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub position: (f64, f64),
    pub size: (f64, f64),
    /// The part not covered by the menu bar and the Dock.
    pub work_position: (f64, f64),
    pub work_size: (f64, f64),
    pub scale: f64,
}

impl Screen {
    fn bounds(&self) -> Area {
        logical(self.position, self.size, self.scale)
    }

    fn work(&self) -> Area {
        logical(self.work_position, self.work_size, self.scale)
    }
}

/// The largest card a page may ask for, shadow included.
const MAX_CARD: (f64, f64) = (480.0, 900.0);

/// The size of the live card, or nothing when it is not a size.
pub fn sanitize_card(width: f64, height: f64) -> Option<(f64, f64)> {
    let fit = |v: f64, max: f64| (v.is_finite() && v > 0.0).then(|| v.ceil().min(max));
    Some((fit(width, MAX_CARD.0)?, fit(height, MAX_CARD.1)?))
}

/// The top right corner of what the menu bar and the Dock leave free.
pub fn top_right(screen: &Screen, (width, height): (f64, f64)) -> Area {
    let work = screen.work();
    let (w, h) = (width.min(work.w), height.min(work.h));
    Area {
        x: work.right() - w,
        y: work.y,
        w,
        h,
    }
}

/// How near to its own corner the card is dropped to go back there for good.
const SNAP: f64 = 28.0;

/// Where the card goes: it hangs from `corner`, its top right, on the screen that
/// has it, and stays whole on it. Without a corner, or when that screen is gone,
/// it hangs in the top right corner of the main screen.
pub fn card(
    screens: &[Screen],
    primary: usize,
    corner: Option<(f64, f64)>,
    size: (f64, f64),
) -> Option<Area> {
    let put = corner.and_then(|(right, y)| {
        // Just inside: the corner itself may be the edge of the next screen.
        let screen = (screens.iter()).find(|s| s.bounds().contains(right - 1.0, y))?;
        let work = screen.work();
        let free = top_right(screen, size);
        Some(Area {
            x: (right - free.w).clamp(work.x, work.right() - free.w),
            y: y.clamp(work.y, work.bottom() - free.h),
            ..free
        })
    });
    put.or_else(|| screens.get(primary).map(|s| top_right(s, size)))
}

/// A dock stays in the work area on its chosen screen, clear of the actual
/// screen edge. Keep its centre steady as the handle opens into the sheet.
pub fn dock(
    screens: &[Screen],
    primary: usize,
    centre: Option<(f64, f64)>,
    size: (f64, f64),
    left: bool,
) -> Option<Area> {
    let saved = centre.and_then(|(x, y)| {
        screens
            .iter()
            .find(|s| s.bounds().contains(x, y))
            .map(|screen| (screen, y))
    });
    let screen = saved.map(|(s, _)| s).or_else(|| screens.get(primary))?;
    let work = screen.work();
    let mut area = top_right(screen, size);
    let gap = MARGIN.min((work.w - area.w) / 2.0);
    area.x = if left { work.x + gap } else { area.x - gap };
    let y = saved.map_or(work.y + work.h / 3.0, |(_, y)| y);
    area.y = (y - area.h / 2.0).clamp(work.y, (work.bottom() - area.h).max(work.y));
    Some(area)
}

/// Whether a window has the size it should, but for the rounding to pixels.
pub fn same_size(is: (f64, f64), wanted: (f64, f64)) -> bool {
    (is.0 - wanted.0).abs() <= 1.0 && (is.1 - wanted.1).abs() <= 1.0
}

/// The corner to remember for a card that was let go at `at`; `None` near its own.
pub fn dropped(screens: &[Screen], primary: usize, at: Area) -> Option<(f64, f64)> {
    // The screen under its middle has it, also when it hangs over an edge.
    let middle = (at.x + at.w / 2.0, at.y + at.h / 2.0);
    let on = (screens.iter()).position(|s| s.bounds().contains(middle.0, middle.1));
    let on = on.unwrap_or(primary);
    let work = screens.get(on)?.work();
    let right = at.right().min(work.right()).max(work.x + at.w.min(work.w));
    let y = at.y.min(work.bottom() - at.h.min(work.h)).max(work.y);
    let home = on == primary && work.right() - right < SNAP && y - work.y < SNAP;
    (!home).then_some((right, y))
}

fn logical(position: (f64, f64), size: (f64, f64), scale: f64) -> Area {
    Area {
        x: position.0 / scale,
        y: position.1 / scale,
        w: size.0 / scale,
        h: size.1 / scale,
    }
}

/// What a click on the tray item reports, as the runtime gives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Click {
    /// Position and size of the tray item, in physical pixels of the screen
    /// the item is on.
    pub rect_position: (f64, f64),
    pub rect_size: (f64, f64),
    /// The mouse position as `cursor_position` reports it: physical pixels
    /// scaled by the primary screen's factor, whatever screen the mouse is on.
    pub cursor: Option<(f64, f64)>,
}

/// The tray item and the usable area of the screen it is on, in logical points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    pub item: Area,
    pub work: Area,
}

/// Finds the screen that holds the clicked item and the item's logical area.
///
/// The item's physical numbers were scaled by its own screen's factor, which
/// cannot be told from the numbers alone: physical x 2000 is logical 1000 on a
/// 2x screen and 2000 on a 1x screen. The mouse is on that screen too, and its
/// position is always scaled by the primary factor, so it names the screen
/// first. Without a usable item (hidden behind the notch or the overflow
/// arrow, reported off screen), the popup hangs from the mouse, then from the
/// right end of the primary screen.
pub fn locate(screens: &[Screen], primary: usize, click: Click) -> Option<Anchor> {
    let primary_screen = screens.get(primary).or_else(|| screens.first())?;

    let cursor = click
        .cursor
        .map(|(x, y)| (x / primary_screen.scale, y / primary_screen.scale));
    let hit = cursor.and_then(|(x, y)| screens.iter().find(|s| s.bounds().contains(x, y)));

    let Some(screen) = hit else {
        let work = primary_screen.work();
        return Some(Anchor {
            item: Area {
                x: work.right() - MARGIN,
                y: work.y,
                w: 0.0,
                h: 0.0,
            },
            work,
        });
    };

    let item = logical(click.rect_position, click.rect_size, screen.scale);
    let usable = item.w > 0.0
        && item.h > 0.0
        && screen
            .bounds()
            .contains(item.x + item.w / 2.0, item.y + item.h / 2.0);
    let item = if usable {
        item
    } else {
        // Hang from the mouse, directly under the menu bar.
        let work = screen.work();
        Area {
            x: cursor.map_or(work.right() - MARGIN, |(x, _)| x),
            y: work.y,
            w: 0.0,
            h: 0.0,
        }
    };
    Some(Anchor {
        item,
        work: screen.work(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub width: f64,
    pub x: f64,
    pub y: f64,
    pub height: f64,
}

/// Centres the popup under the item and keeps it inside the usable area.
#[cfg(test)]
fn place(anchor: Anchor, height: f64) -> Placement {
    place_popup(anchor, height, false)
}

pub fn place_popup(anchor: Anchor, height: f64, wide: bool) -> Placement {
    let width = if wide { 680_f64 } else { WIDTH }.min(anchor.work.w);
    let Anchor { item, work } = anchor;

    let lowest_top = (work.bottom() - MARGIN - MIN_HEIGHT).max(work.y);
    let y = (item.bottom() + GAP).clamp(work.y, lowest_top);

    let left = work.x + MARGIN;
    let right = work.right() - MARGIN - width;
    let x = if right < left {
        work.x
    } else {
        (item.x + item.w / 2.0 - width / 2.0).clamp(left, right)
    };

    Placement {
        width,
        x,
        y,
        height: fit_height(height, y, work),
    }
}

/// A requested height as the page may ask for it. `None` for a number that is
/// not a size at all.
pub fn sanitize_height(requested: f64) -> Option<f64> {
    requested
        .is_finite()
        .then(|| requested.clamp(MIN_HEIGHT, MAX_HEIGHT))
}

/// The height that fits between `top` and the bottom of the usable area.
pub fn fit_height(wanted: f64, top: f64, work: Area) -> f64 {
    let room = (work.bottom() - MARGIN - top).max(0.0);
    wanted.min(room).max(MIN_HEIGHT.min(room))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2x laptop screen of 1512 x 982 points at the origin, with a 38 point
    /// menu bar and a 70 point Dock.
    fn laptop() -> Screen {
        Screen {
            position: (0.0, 0.0),
            size: (3024.0, 1964.0),
            work_position: (0.0, 76.0),
            work_size: (3024.0, 1964.0 - 76.0 - 140.0),
            scale: 2.0,
        }
    }

    /// A 1x external screen of 1920 x 1080 points whose left edge is at
    /// logical x, with a 24 point menu bar.
    fn external(x: f64) -> Screen {
        Screen {
            position: (x, 0.0),
            size: (1920.0, 1080.0),
            work_position: (x, 24.0),
            work_size: (1920.0, 1056.0),
            scale: 1.0,
        }
    }

    fn item_click(rect_position: (f64, f64), rect_size: (f64, f64), cursor: (f64, f64)) -> Click {
        Click {
            rect_position,
            rect_size,
            cursor: Some(cursor),
        }
    }

    fn anchor_at(screens: &[Screen], item_x: f64, scale: f64, cursor_x: f64) -> Anchor {
        // The item is 30 x 24 points; the mouse is 10 points inside it, 10 down.
        let click = item_click(
            (item_x * scale, 0.0),
            (30.0 * scale, 24.0 * scale),
            // `cursor_position` scales by the primary screen, the first here.
            ((cursor_x) * screens[0].scale, 10.0 * screens[0].scale),
        );
        locate(screens, 0, click).expect("an anchor")
    }

    #[test]
    fn centres_under_the_item_on_one_screen() {
        let anchor = anchor_at(&[laptop()], 1000.0, 2.0, 1010.0);
        assert_eq!(anchor.item.x, 1000.0);
        assert_eq!(anchor.item.w, 30.0);
        assert_eq!(anchor.item.h, 24.0);
        let p = place(anchor, 400.0);
        assert_eq!(p.x, 1015.0 - WIDTH / 2.0);
        // The usable area starts at 38 points, below the item.
        assert_eq!(p.y, 38.0);
        assert_eq!(p.height, 400.0);
    }

    #[test]
    fn expanded_report_stays_on_screen_and_restores_the_original_position() {
        let screens = [laptop()];
        let anchor = anchor_at(&screens, 1490.0, 2.0, 1500.0);
        let compact = place(anchor, 400.);
        let wide = place_popup(anchor, 650., true);
        assert!(wide.width > compact.width);
        assert!(wide.x + wide.width <= anchor.work.right() - MARGIN);
        assert_eq!(place_popup(anchor, 400., false), compact);
    }

    #[test]
    fn stays_inside_the_screen_edges() {
        let screens = [laptop()];
        let right = place(anchor_at(&screens, 1490.0, 2.0, 1500.0), 300.0);
        assert_eq!(right.x, 1512.0 - 8.0 - WIDTH);
        let left = place(anchor_at(&screens, 2.0, 2.0, 10.0), 300.0);
        assert_eq!(left.x, 8.0);
    }

    #[test]
    fn a_1x_screen_to_the_right_of_a_2x_one_is_told_apart() {
        // Physical x 2000 is logical 1000 on the 2x screen, but this item is on
        // the 1x screen, at logical 2000. The mouse says which.
        let screens = [laptop(), external(1512.0)];
        let anchor = anchor_at(&screens, 2000.0, 1.0, 2010.0);
        assert_eq!(anchor.item.x, 2000.0);
        assert_eq!(anchor.work.x, 1512.0);
        let p = place(anchor, 400.0);
        assert_eq!(p.x, 2015.0 - WIDTH / 2.0);
        assert_eq!(p.y, 28.0);
    }

    #[test]
    fn a_screen_at_negative_coordinates() {
        let screens = [laptop(), external(-1920.0)];
        let p = place(anchor_at(&screens, -300.0, 1.0, -290.0), 400.0);
        assert_eq!(p.x, -285.0 - WIDTH / 2.0);
        // Near the right edge it stays on that screen, not on the laptop.
        let p = place(anchor_at(&screens, -20.0, 1.0, -10.0), 400.0);
        assert_eq!(p.x, -8.0 - WIDTH);
        // And near the left edge.
        let p = place(anchor_at(&screens, -1915.0, 1.0, -1905.0), 400.0);
        assert_eq!(p.x, -1920.0 + 8.0);
    }

    #[test]
    fn a_2x_screen_at_negative_coordinates() {
        let second = Screen {
            position: (-2560.0, 0.0),
            size: (2560.0, 1440.0),
            work_position: (-2560.0, 48.0),
            work_size: (2560.0, 1392.0),
            scale: 2.0,
        };
        let anchor = anchor_at(&[laptop(), second], -500.0, 2.0, -490.0);
        assert_eq!(anchor.item.x, -500.0);
        assert_eq!(anchor.work.x, -1280.0);
        assert_eq!(place(anchor, 400.0).x, -485.0 - WIDTH / 2.0);
    }

    #[test]
    fn a_screen_above_the_primary_has_negative_y() {
        let above = Screen {
            position: (0.0, -1080.0),
            size: (1920.0, 1080.0),
            work_position: (0.0, -1056.0),
            work_size: (1920.0, 1056.0),
            scale: 1.0,
        };
        let click = Click {
            rect_position: (500.0, -1080.0),
            rect_size: (30.0, 24.0),
            cursor: Some((1020.0 * 2.0, -1070.0 * 2.0)),
        };
        let anchor = locate(&[laptop(), above], 0, click).unwrap();
        assert_eq!(anchor.item.y, -1080.0);
        assert_eq!(place(anchor, 400.0).y, -1052.0);
    }

    #[test]
    fn an_item_reported_off_screen_hangs_from_the_mouse() {
        // Behind the notch or the overflow arrow: the rect is nowhere useful.
        let click = item_click((-500.0, -500.0), (0.0, 0.0), (1400.0 * 2.0, 10.0 * 2.0));
        let anchor = locate(&[laptop()], 0, click).unwrap();
        assert_eq!((anchor.item.x, anchor.item.y), (1400.0, 38.0));
        let p = place(anchor, 400.0);
        assert_eq!(p.x, 1512.0 - 8.0 - WIDTH);
        assert_eq!(p.y, 42.0);
    }

    #[test]
    fn without_a_mouse_it_hangs_from_the_right_end_of_the_primary_screen() {
        let click = Click {
            rect_position: (0.0, 0.0),
            rect_size: (0.0, 0.0),
            cursor: None,
        };
        let anchor = locate(&[laptop()], 0, click).unwrap();
        let p = place(anchor, 400.0);
        assert_eq!(p.x, 1512.0 - 8.0 - WIDTH);
        assert_eq!(locate(&[], 0, click), None);
    }

    #[test]
    fn height_never_leaves_the_screen() {
        let anchor = anchor_at(&[laptop()], 1000.0, 2.0, 1010.0);
        // Usable area ends at 912 points; popup top is 38, margin is 8.
        assert_eq!(place(anchor, 5000.0).height, 912.0 - 8.0 - 38.0);
        assert_eq!(place(anchor, 50.0).height, MIN_HEIGHT);
        // A request taller than the room is cut to the room, not past it.
        assert_eq!(fit_height(900.0, 500.0, anchor.work), 912.0 - 8.0 - 500.0);
        // Too little room for the minimum: the room wins.
        assert_eq!(fit_height(900.0, 880.0, anchor.work), 24.0);
        assert_eq!(fit_height(900.0, 990.0, anchor.work), 0.0);
    }

    #[test]
    fn the_popup_moves_up_when_the_item_is_low_on_the_screen() {
        let mut anchor = anchor_at(&[laptop()], 1000.0, 2.0, 1010.0);
        anchor.item.y = 880.0;
        let p = place(anchor, 400.0);
        assert_eq!(p.y, 912.0 - 8.0 - MIN_HEIGHT);
        assert_eq!(p.height, MIN_HEIGHT);
    }

    #[test]
    fn requested_heights_are_sanitised() {
        assert_eq!(sanitize_height(f64::NAN), None);
        assert_eq!(sanitize_height(f64::INFINITY), None);
        assert_eq!(sanitize_height(f64::NEG_INFINITY), None);
        assert_eq!(sanitize_height(-5.0), Some(MIN_HEIGHT));
        assert_eq!(sanitize_height(0.0), Some(MIN_HEIGHT));
        assert_eq!(sanitize_height(480.5), Some(480.5));
        assert_eq!(sanitize_height(1e9), Some(MAX_HEIGHT));
    }

    #[test]
    fn a_card_without_a_screen_has_no_place_and_gets_its_size_later() {
        // The displays sleep.
        assert_eq!(card(&[], 0, Some((900.0, 200.0)), (388.0, 201.0)), None);
        assert!(!same_size((1.0, 1.0), (388.0, 201.0)));
        assert!(same_size((388.5, 200.5), (388.0, 201.0)));
    }

    #[test]
    fn dock_keeps_its_side_and_centre_without_covering_the_screen_edge() {
        let displays = [laptop(), external(-1920.0)];
        let handle = dock(&displays, 0, None, (52.0, 94.0), false).unwrap();
        let sheet = dock(&displays, 0, None, (436.0, 360.0), false).unwrap();
        assert_eq!(handle.right(), 1512.0 - MARGIN);
        assert_eq!(handle.right(), sheet.right());
        assert!((handle.y + handle.h / 2.0 - sheet.y - sheet.h / 2.0).abs() < 0.01);
        let saved = Some((-400.0, 26.0));
        let other = dock(&displays, 0, saved, (436.0, 360.0), true).unwrap();
        assert_eq!(other.x, -1920.0 + MARGIN);
        assert_eq!(other.y, 24.0);
        let fallback = dock(&displays[..1], 0, saved, (436.0, 360.0), false).unwrap();
        assert_eq!(fallback, sheet);
        assert!(dock(&[], 0, saved, (42.0, 80.0), true).is_none());
    }

    #[test]
    fn the_live_card_hangs_in_the_top_right_corner() {
        let screen = Screen {
            position: (0.0, 0.0),
            size: (3024.0, 1964.0),
            work_position: (0.0, 74.0),
            work_size: (3024.0, 1890.0),
            scale: 2.0,
        };
        let hung = top_right(&screen, (360.0, 200.0));
        assert_eq!(
            (hung.x, hung.y, hung.w, hung.h),
            (1152.0, 37.0, 360.0, 200.0)
        );
        assert_eq!(top_right(&screen, (360.0, 2000.0)).h, 945.0);

        // Put somewhere else it hangs from there, and grows to the left and down.
        let put = |corner, size| {
            let c = card(&[screen], 0, corner, size).unwrap();
            (c.x, c.y, c.w, c.h)
        };
        assert_eq!(
            put(Some((900.0, 300.0)), (160.0, 60.0)),
            (740.0, 300.0, 160.0, 60.0)
        );
        assert_eq!(
            put(Some((900.0, 300.0)), (360.0, 200.0)),
            (540.0, 300.0, 360.0, 200.0)
        );
        // Near an edge it opens away from it.
        assert_eq!(
            put(Some((160.0, 920.0)), (360.0, 200.0)),
            (0.0, 782.0, 360.0, 200.0)
        );
        // Its screen is gone.
        assert_eq!(
            put(Some((2500.0, 300.0)), (360.0, 200.0)),
            (1152.0, 37.0, 360.0, 200.0)
        );

        let drop = |x, y| {
            dropped(
                &[screen],
                0,
                Area {
                    x,
                    y,
                    w: 160.0,
                    h: 60.0,
                },
            )
        };
        assert_eq!(drop(740.0, 300.0), Some((900.0, 300.0)));
        assert_eq!(drop(1340.0, 50.0), None, "back in its corner");
        assert_eq!(drop(-40.0, 960.0), Some((160.0, 922.0)), "kept whole");
        assert_eq!(sanitize_card(300.2, 99999.0), Some((301.0, MAX_CARD.1)));
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(sanitize_card(bad, 10.0), None);
        }
    }
}
