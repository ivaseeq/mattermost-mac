use local_state::WindowFrame;

pub(super) fn overlap(frame: WindowFrame, area: WindowFrame) -> f64 {
    let horizontal = (frame.x + frame.width).min(area.x + area.width) - frame.x.max(area.x);
    let vertical = (frame.y + frame.height).min(area.y + area.height) - frame.y.max(area.y);
    horizontal.max(0.0) * vertical.max(0.0)
}

/// Work areas are in AppKit's global coordinate space. The first is the
/// primary display. No backing scale or display identity enters the record.
pub(super) fn fit(
    saved: WindowFrame,
    areas: &[WindowFrame],
    min_width: f64,
    min_height: f64,
) -> Option<WindowFrame> {
    if !saved.is_valid()
        || !min_width.is_finite()
        || !min_height.is_finite()
        || min_width < 1.0
        || min_height < 1.0
    {
        return None;
    }

    let mut best = None;
    let mut best_overlap = -1.0;
    for area in areas.iter().copied() {
        if !area.is_valid() || area.width < min_width || area.height < min_height {
            continue;
        }
        let intersection = overlap(saved, area);
        if intersection > best_overlap {
            best = Some(area);
            best_overlap = intersection;
        }
    }
    let area = best?;
    let width = saved.width.clamp(min_width, area.width);
    let height = saved.height.clamp(min_height, area.height);
    let (x, y) = if best_overlap > 0.0 {
        (
            saved.x.clamp(area.x, area.x + (area.width - width)),
            saved.y.clamp(area.y, area.y + (area.height - height)),
        )
    } else {
        (
            area.x + (area.width - width) / 2.0,
            area.y + (area.height - height) / 2.0,
        )
    };
    Some(WindowFrame {
        x,
        y,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: f64, y: f64, width: f64, height: f64) -> WindowFrame {
        WindowFrame {
            x,
            y,
            width,
            height,
        }
    }
    const PRIMARY: WindowFrame = rect(0.0, 60.0, 1440.0, 820.0);
    const SECONDARY: WindowFrame = rect(-1800.0, -200.0, 1800.0, 1000.0);

    fn restore(frame: WindowFrame, areas: &[WindowFrame]) -> Option<WindowFrame> {
        fit(frame, areas, 640.0, 528.0)
    }

    #[test]
    fn keeps_frames_on_the_current_primary_and_negative_displays() {
        for frame in [
            rect(240.0, 160.0, 900.0, 620.0),
            rect(-1500.0, -150.0, 1000.0, 650.0),
        ] {
            assert_eq!(restore(frame, &[PRIMARY, SECONDARY]), Some(frame));
        }
    }

    #[test]
    fn centers_the_window_when_its_display_is_disconnected() {
        let frame = rect(-1500.0, -150.0, 1000.0, 620.0);
        assert_eq!(
            restore(frame, &[PRIMARY]),
            Some(rect(220.0, 160.0, 1000.0, 620.0))
        );
    }

    #[test]
    fn fits_oversized_frames_to_the_available_desktop_after_rescale() {
        // A 2x display still supplies logical points. Simulate it now
        // exposing a smaller visible frame with a Dock on the left.
        let frame = rect(20.0, 60.0, 1380.0, 820.0);
        let rescaled = rect(72.0, 0.0, 952.0, 720.0);
        assert_eq!(restore(frame, &[rescaled]), Some(rescaled));

        let same_logical_area_at_a_different_backing_scale = PRIMARY;
        assert_eq!(
            restore(frame, &[same_logical_area_at_a_different_backing_scale]),
            Some(frame)
        );
    }

    #[test]
    fn uses_largest_intersection_and_keeps_the_minimum_decorated_size() {
        let straddled = rect(-500.0, -210.0, 650.0, 530.0);
        assert_eq!(
            restore(straddled, &[PRIMARY, SECONDARY]),
            Some(rect(-650.0, -200.0, 650.0, 530.0))
        );
        let undersized = rect(1400.0, 810.0, 39.0, 50.0);
        assert_eq!(
            restore(undersized, &[PRIMARY]),
            Some(rect(800.0, 352.0, 640.0, 528.0))
        );
    }

    #[test]
    fn rejects_invalid_frames_and_displays_smaller_than_the_minimum() {
        let tiny = rect(0.0, 0.0, 625.0, 500.0);
        assert_eq!(restore(PRIMARY, &[tiny]), None);
        assert_eq!(restore(rect(f64::NAN, 0.0, 900.0, 650.0), &[PRIMARY]), None);
        assert_eq!(restore(rect(0.0, 0.0, 0.0, 650.0), &[PRIMARY]), None);
        assert_eq!(restore(PRIMARY, &[]), None);
    }
}
