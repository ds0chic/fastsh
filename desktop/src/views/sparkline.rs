use gpui_kit::{
    AnyElement, Hsla, IntoElement, PathBuilder, Pixels, Point, Styled, canvas, linear_color_stop,
    linear_gradient, point, px,
};

use crate::views::smooth_area::monotone_cubic_segments;

#[derive(Debug, Clone, Copy)]
pub struct SparklineStyle {
    pub color: Hsla,
    pub stroke_px: f32,
    pub fill_top_alpha: f32,
    pub pad_top_ratio: f32,
}

/// Renders an Argus-style smooth Fritsch-Carlson monotone Bezier sparkline with soft vertical fill.
pub fn render_sparkline(values: Vec<f64>, style: SparklineStyle) -> AnyElement {
    canvas(
        move |_, _, _| {},
        move |bounds, _, window, _| {
            let w = bounds.size.width;
            let h = bounds.size.height;
            if w <= px(2.0) || h <= px(2.0) {
                return;
            }
            let bottom_y = bounds.bottom() - px(2.5);
            if values.len() < 2 {
                let mut sb = PathBuilder::stroke(px(style.stroke_px));
                sb.move_to(point(bounds.left(), bottom_y - px(2.0)));
                sb.line_to(point(bounds.right(), bottom_y - px(2.0)));
                if let Ok(path) = sb.build() {
                    window.paint_path(path, style.color.opacity(0.45));
                }
                return;
            }

            let max_val = values.iter().copied().fold(0.0_f64, f64::max);
            let usable_h = (h - px(5.0)).max(px(1.0)) * (1.0 - style.pad_top_ratio.clamp(0.0, 0.5));
            let n = values.len();
            let raw_pts: Vec<(f32, f32)> = values
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let x = bounds.left() + w * (i as f32 / (n - 1) as f32);
                    let y = if max_val <= 0.0 {
                        bottom_y - px(1.0)
                    } else {
                        let norm = (v.max(0.0) / max_val).clamp(0.0, 1.0) as f32;
                        bottom_y - usable_h * norm
                    };
                    (x.as_f32(), y.as_f32())
                })
                .collect();

            let segs = monotone_cubic_segments(&raw_pts);
            let first = pt(raw_pts[0]);
            let last = pt(raw_pts[raw_pts.len() - 1]);

            let mut fill_builder = PathBuilder::fill();
            fill_builder.move_to(point(first.x, bottom_y));
            fill_builder.line_to(first);
            for (c1, c2, p_next) in &segs {
                // `cubic_bezier_to` takes `to` as its FIRST argument in gpui-fast.
                fill_builder.cubic_bezier_to(pt(*p_next), pt(*c1), pt(*c2));
            }
            fill_builder.line_to(point(last.x, bottom_y));
            fill_builder.line_to(point(first.x, bottom_y));
            if let Ok(path) = fill_builder.build() {
                window.paint_path(
                    path,
                    linear_gradient(
                        180.0,
                        linear_color_stop(style.color.opacity(style.fill_top_alpha), 0.0),
                        linear_color_stop(style.color.opacity(0.0), 1.0),
                    ),
                );
            }

            let mut stroke_builder = PathBuilder::stroke(px(style.stroke_px));
            stroke_builder.move_to(first);
            for (c1, c2, p_next) in &segs {
                stroke_builder.cubic_bezier_to(pt(*p_next), pt(*c1), pt(*c2));
            }
            if let Ok(path) = stroke_builder.build() {
                window.paint_path(path, style.color);
            }
        },
    )
    .size_full()
    .into_any_element()
}

fn pt(xy: (f32, f32)) -> Point<Pixels> {
    point(px(xy.0), px(xy.1))
}
