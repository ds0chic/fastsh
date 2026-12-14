use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::plot::{
    AxisText, Grid, Plot, PlotAppear, PlotAxis, PlotElement, TooltipState,
    label::{TEXT_GAP, TEXT_SIZE, Text, measure_text_width},
    scale::{Scale, ScalePoint},
    tooltip::{CrossLine, Dot, Tooltip},
};
use gpui_kit::{
    AnyElement, App, Bounds, ContentMask, ElementId, Hsla, IntoElement, ParentElement as _,
    PathBuilder, Pixels, Point, SharedString, Size, TextAlign, Window, linear_color_stop,
    linear_gradient, point, px,
};

const TOP_GUTTER: f32 = TEXT_SIZE + TEXT_GAP * 3.0;
const BOTTOM_GUTTER: f32 = TEXT_SIZE + TEXT_GAP * 4.0;
const CURVE_INSET_Y: f32 = 7.0;
const GRID_ROWS: usize = 4;
const GRID_COLS: usize = 6;
const HOVER_DOT_SIZE: Pixels = px(8.0);
const HOVER_HALO_SIZE: Pixels = px(20.0);

#[derive(Clone)]
pub struct AreaDatum {
    pub label: SharedString,
    pub value: f64,
    pub commands: u64,
    pub turns_avoided: u64,
    pub bytes_saved: u64,
    pub sent_b: u64,
    pub failures: u64,
    pub spills: u64,
}

type TickFormatter = Rc<dyn Fn(f64) -> String>;
type TooltipBuilder = Rc<dyn Fn(&AreaDatum, &mut Window, &mut App) -> AnyElement>;

/// Argus-style enclosing rounded-frame area chart with Fritsch-Carlson monotone cubic curves.
pub struct SmoothAreaChart {
    id: ElementId,
    data: Vec<AreaDatum>,
    stroke: Hsla,
    unit_label: SharedString,
    y_tick_format: TickFormatter,
    tooltip_builder: Option<TooltipBuilder>,
    appear_epoch: u64,
    appear_progress: f32,
}

impl SmoothAreaChart {
    pub fn new(id: impl Into<ElementId>, data: Vec<AreaDatum>, stroke: Hsla) -> Self {
        Self {
            id: id.into(),
            data,
            stroke,
            unit_label: SharedString::default(),
            y_tick_format: Rc::new(|v| format!("{v:.0}")),
            tooltip_builder: None,
            appear_epoch: 0,
            appear_progress: 1.0,
        }
    }

    pub fn appear_key(mut self, epoch: u64) -> Self {
        self.appear_epoch = epoch;
        self
    }

    pub fn unit_label(mut self, unit: impl Into<SharedString>) -> Self {
        self.unit_label = unit.into();
        self
    }

    pub fn y_tick_format(mut self, fmt: impl Fn(f64) -> String + 'static) -> Self {
        self.y_tick_format = Rc::new(fmt);
        self
    }

    pub fn tooltip_content<E: IntoElement>(
        mut self,
        f: impl Fn(&AreaDatum, &mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.tooltip_builder = Some(Rc::new(move |d, w, cx| f(d, w, cx).into_any_element()));
        self
    }

    fn max_domain_value(&self) -> f64 {
        let m = self
            .data
            .iter()
            .map(|d| d.value.max(0.0))
            .fold(0.0_f64, f64::max);
        if m > 0.0 { m } else { 1.0 }
    }

    fn y_pixel(&self, value: f64, hi: f64, plot_top: f32, plot_h: f32) -> f32 {
        let floor_y = plot_top + plot_h - CURVE_INSET_Y;
        let usable = (plot_h - CURVE_INSET_Y * 2.0).max(1.0);
        let ratio = (value.max(0.0) / hi).clamp(0.0, 1.0) as f32;
        floor_y - ratio * usable
    }

    fn x_scale(&self, width: f32) -> ScalePoint<usize> {
        let len = self.data.len();
        ScalePoint::new(0..len, [2.0, (width - 2.0).max(3.0)])
    }
}

impl IntoElement for SmoothAreaChart {
    type Element = PlotElement<Self>;

    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for SmoothAreaChart {
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if self.data.is_empty() {
            return;
        }
        let width = bounds.size.width.as_f32().max(4.0);
        let total_h = bounds.size.height.as_f32();
        let plot_top = TOP_GUTTER;
        let plot_h = (total_h - TOP_GUTTER - BOTTOM_GUTTER).max(20.0);
        let plot_bottom = plot_top + plot_h;
        let hi = self.max_domain_value();
        let x_scale = self.x_scale(width);

        let plot_bounds = Bounds {
            origin: bounds.origin + point(px(0.0), px(plot_top)),
            size: Size::new(px(width), px(plot_h)),
        };

        // Argus solid matrix grid inside the rounded plot frame.
        let grid_ys: Vec<f32> = (1..GRID_ROWS)
            .map(|i| plot_h * (i as f32 / GRID_ROWS as f32))
            .collect();
        let grid_xs: Vec<f32> = (1..GRID_COLS)
            .map(|i| width * (i as f32 / GRID_COLS as f32))
            .collect();
        Grid::new()
            .x(grid_xs)
            .y(grid_ys)
            .stroke(cx.theme().border.opacity(0.65))
            .paint(&plot_bounds, window);

        // Top labels: unit on left, peak ceiling on right.
        let peak_str = SharedString::from((self.y_tick_format)(hi));
        let top_labels = vec![
            Text::new(
                self.unit_label.clone(),
                point(px(0.0), px(0.0)),
                cx.theme().muted_foreground,
            ),
            Text::new(
                peak_str,
                point(px(width), px(0.0)),
                cx.theme().muted_foreground,
            )
            .align(TextAlign::Right),
        ];
        gpui_kit::component::plot::PlotLabel::new(top_labels).paint(&bounds, window, cx);

        // Subtle `0` baseline marker tucked neatly inside bottom-right of frame.
        let zero_lbl = vec![
            Text::new(
                "0",
                point(px(width - 6.0), px(plot_bottom - TEXT_SIZE - 4.0)),
                cx.theme().muted_foreground.opacity(0.75),
            )
            .align(TextAlign::Right),
        ];
        gpui_kit::component::plot::PlotLabel::new(zero_lbl).paint(&bounds, window, cx);

        // Flush-aligned X-axis date/hour labels beneath the frame.
        let x_labels = build_x_labels(
            &self.data,
            &x_scale,
            width,
            cx.theme().muted_foreground,
            window,
        );
        PlotAxis::new()
            .x(plot_bottom)
            .x_axis(false)
            .x_label(x_labels)
            .paint(&bounds, window, cx);

        let pts: Vec<(f32, f32)> = self
            .data
            .iter()
            .enumerate()
            .filter_map(|(i, d)| {
                let x = x_scale.tick_at(i)?;
                let y = self.y_pixel(d.value, hi, plot_top, plot_h);
                Some((bounds.origin.x.as_f32() + x, bounds.origin.y.as_f32() + y))
            })
            .collect();

        if !pts.is_empty() {
            let floor_y = bounds.origin.y.as_f32() + plot_bottom;
            let segments = monotone_cubic_segments(&pts);

            let mut fill_builder = PathBuilder::fill();
            fill_builder.move_to(point(px(pts[0].0), px(floor_y)));
            fill_builder.line_to(point(px(pts[0].0), px(pts[0].1)));
            for (c1, c2, p_next) in &segments {
                fill_builder.cubic_bezier_to(
                    point(px(p_next.0), px(p_next.1)),
                    point(px(c1.0), px(c1.1)),
                    point(px(c2.0), px(c2.1)),
                );
            }
            if let Some(last) = pts.last() {
                fill_builder.line_to(point(px(last.0), px(floor_y)));
            }
            fill_builder.close();

            let mut stroke_builder = PathBuilder::stroke(px(1.8));
            stroke_builder.move_to(point(px(pts[0].0), px(pts[0].1)));
            for (c1, c2, p_next) in &segments {
                stroke_builder.cubic_bezier_to(
                    point(px(p_next.0), px(p_next.1)),
                    point(px(c1.0), px(c1.1)),
                    point(px(c2.0), px(c2.1)),
                );
            }

            let reveal_w = if self.appear_progress < 1.0 {
                width * self.appear_progress.max(0.0)
            } else {
                width
            };
            let frame_clip = ContentMask {
                bounds: Bounds::from_corners(
                    plot_bounds.origin,
                    plot_bounds.origin + point(px(reveal_w), px(plot_h)),
                ),
            };
            window.with_content_mask(Some(frame_clip), |window| {
                if let Ok(fill_path) = fill_builder.build() {
                    window.paint_path(
                        fill_path,
                        linear_gradient(
                            180.0,
                            linear_color_stop(self.stroke.opacity(0.24), 0.0),
                            linear_color_stop(self.stroke.opacity(0.0), 1.0),
                        ),
                    );
                }
                if let Ok(stroke_path) = stroke_builder.build() {
                    window.paint_path(stroke_path, self.stroke);
                }
            });
        }

        // Paint crisp 1px rounded plot frame border on top.
        if let Some(frame_path) = rounded_rect_stroke_path(plot_bounds, 4.0) {
            window.paint_path(frame_path, self.stroke.opacity(0.32));
        }
    }

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn interactive(&self) -> bool {
        true
    }

    fn appear(&mut self, appear: PlotAppear, _window: &mut Window, _cx: &mut App) {
        self.appear_progress = appear.progress();
    }

    fn appear_generation(&self) -> Option<u64> {
        Some(self.appear_epoch)
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _cx: &App,
    ) -> Option<TooltipState> {
        let total_h = bounds.size.height.as_f32();
        let plot_top = TOP_GUTTER;
        let plot_h = (total_h - TOP_GUTTER - BOTTOM_GUTTER).max(20.0);
        let py = position.y.as_f32();
        if py < plot_top || py > plot_top + plot_h {
            return None;
        }
        let x_scale = self.x_scale(bounds.size.width.as_f32());
        let idx = x_scale.nearest_index(position.x.as_f32());
        let d = self.data.get(idx)?;
        let x_tick = x_scale.tick_at(idx)?;
        let y_tick = self.y_pixel(d.value, self.max_domain_value(), plot_top, plot_h);
        Some(TooltipState::new(
            idx,
            point(px(x_tick), position.y),
            vec![point(px(x_tick), px(y_tick))],
        ))
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let d = self.data.get(state.index)?;
        let builder = self.tooltip_builder.as_ref()?;
        let total_h = bounds.size.height.as_f32();
        let plot_h = (total_h - TOP_GUTTER - BOTTOM_GUTTER).max(20.0);
        let dot_stroke = cx.theme().background;
        let stroke = self.stroke;
        let tooltip = Tooltip::new(cursor, bounds.size)
            .gap(px(8.0))
            .cross_line(CrossLine::new(state.cross_line).span(TOP_GUTTER, plot_h))
            .dots(state.dots.iter().map(|pt| {
                Dot::new(*pt)
                    .size(HOVER_DOT_SIZE)
                    .halo(HOVER_HALO_SIZE)
                    .stroke(dot_stroke)
                    .fill(stroke)
            }))
            .child(builder(d, window, cx));
        Some(tooltip.into_any_element())
    }
}

fn rounded_rect_stroke_path(bounds: Bounds<Pixels>, radius: f32) -> Option<gpui_kit::Path> {
    let x0 = bounds.origin.x.as_f32() + 0.5;
    let y0 = bounds.origin.y.as_f32() + 0.5;
    let x1 = bounds.right().as_f32() - 0.5;
    let y1 = bounds.bottom().as_f32() - 0.5;
    let r = radius.min((x1 - x0) * 0.5).min((y1 - y0) * 0.5).max(0.0);
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::stroke(px(1.0));
    b.move_to(point(px(x0 + r), px(y0)));
    b.line_to(point(px(x1 - r), px(y0)));
    b.cubic_bezier_to(
        point(px(x1), px(y0 + r)),
        point(px(x1 - r + k), px(y0)),
        point(px(x1), px(y0 + r - k)),
    );
    b.line_to(point(px(x1), px(y1 - r)));
    b.cubic_bezier_to(
        point(px(x1 - r), px(y1)),
        point(px(x1), px(y1 - r + k)),
        point(px(x1 - r + k), px(y1)),
    );
    b.line_to(point(px(x0 + r), px(y1)));
    b.cubic_bezier_to(
        point(px(x0), px(y1 - r)),
        point(px(x0 + r - k), px(y1)),
        point(px(x0), px(y1 - r + k)),
    );
    b.line_to(point(px(x0), px(y0 + r)));
    b.cubic_bezier_to(
        point(px(x0 + r), px(y0)),
        point(px(x0), px(y0 + r - k)),
        point(px(x0 + r - k), px(y0)),
    );
    b.close();
    b.build().ok()
}

fn build_x_labels(
    data: &[AreaDatum],
    x_scale: &ScalePoint<usize>,
    width: f32,
    color: Hsla,
    window: &mut Window,
) -> Vec<AxisText> {
    let len = data.len();
    if len == 0 {
        return Vec::new();
    }
    let indices: Vec<usize> = if len <= 8 {
        (0..len).collect()
    } else {
        let count = 7usize;
        let mut out = Vec::with_capacity(count);
        for k in 0..count {
            let ix = ((k as f32 * (len - 1) as f32) / (count - 1) as f32).round() as usize;
            if out.last().copied() != Some(ix) {
                out.push(ix);
            }
        }
        out
    };
    indices
        .into_iter()
        .filter_map(|i| {
            let tick = x_scale.tick_at(i)?;
            let align = if i == 0 {
                TextAlign::Left
            } else if i + 1 == len {
                TextAlign::Right
            } else {
                TextAlign::Center
            };
            let w = measure_text_width(&data[i].label, px(TEXT_SIZE), window);
            let clamped_tick = if i == 0 {
                tick.max(0.0)
            } else if i + 1 == len {
                tick.min(width)
            } else {
                tick.clamp(w * 0.5, (width - w * 0.5).max(w * 0.5))
            };
            Some(AxisText::new(data[i].label.clone(), clamped_tick, color).align(align))
        })
        .collect()
}

pub(crate) type CubicSegment = ((f32, f32), (f32, f32), (f32, f32));

/// Computes Fritsch-Carlson monotone cubic Hermite Bezier segments `(c1, c2, p_next)`.
pub(crate) fn monotone_cubic_segments(pts: &[(f32, f32)]) -> Vec<CubicSegment> {
    let n = pts.len();
    if n < 2 {
        return Vec::new();
    }
    let segs = n - 1;
    let mut dx = vec![0.0_f32; segs];
    let mut d = vec![0.0_f32; segs];
    for i in 0..segs {
        let delta_x = (pts[i + 1].0 - pts[i].0).max(1e-4);
        dx[i] = delta_x;
        d[i] = (pts[i + 1].1 - pts[i].1) / delta_x;
    }

    let mut m = vec![0.0_f32; n];
    if n == 2 {
        m[0] = d[0];
        m[1] = d[0];
    } else {
        for i in 1..n - 1 {
            if d[i - 1] * d[i] <= 0.0 {
                m[i] = 0.0;
            } else {
                let w1 = 2.0 * dx[i] + dx[i - 1];
                let w2 = dx[i] + 2.0 * dx[i - 1];
                m[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
            }
        }
        m[0] = endpoint_slope(dx[0], dx[1], d[0], d[1]);
        m[n - 1] = endpoint_slope(dx[segs - 1], dx[segs - 2], d[segs - 1], d[segs - 2]);
    }

    for i in 0..segs {
        if d[i].abs() < 1e-6 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let a = m[i] / d[i];
            let b = m[i + 1] / d[i];
            let sq = a * a + b * b;
            if sq > 9.0 {
                let tau = 3.0 / sq.sqrt();
                m[i] = tau * a * d[i];
                m[i + 1] = tau * b * d[i];
            }
        }
    }

    (0..segs)
        .map(|i| {
            let p0 = pts[i];
            let p1 = pts[i + 1];
            let third_dx = dx[i] / 3.0;
            let y_lo = p0.1.min(p1.1);
            let y_hi = p0.1.max(p1.1);
            let c1 = (p0.0 + third_dx, (p0.1 + m[i] * third_dx).clamp(y_lo, y_hi));
            let c2 = (
                p1.0 - third_dx,
                (p1.1 - m[i + 1] * third_dx).clamp(y_lo, y_hi),
            );
            (c1, c2, p1)
        })
        .collect()
}

fn endpoint_slope(h0: f32, h1: f32, d0: f32, d1: f32) -> f32 {
    let raw = ((2.0 * h0 + h1) * d0 - h0 * d1) / (h0 + h1).max(1e-4);
    if raw * d0 <= 0.0 {
        0.0
    } else if d0 * d1 <= 0.0 && raw.abs() > 3.0 * d0.abs() {
        3.0 * d0
    } else {
        raw.clamp(-3.0 * d0.abs(), 3.0 * d0.abs())
    }
}

#[cfg(test)]
mod tests {
    use super::monotone_cubic_segments;

    #[test]
    fn monotone_spline_is_smooth_and_never_overshoots_zero_or_peak() {
        let vals = [0.0_f32, 12.0, 244.0, 183.0, 0.0, 0.0, 208.0];
        let pts: Vec<(f32, f32)> = vals
            .iter()
            .enumerate()
            .map(|(i, v)| (i as f32 * 100.0, 200.0 - v * 0.7))
            .collect();
        let segs = monotone_cubic_segments(&pts);
        assert_eq!(segs.len(), pts.len() - 1);

        for (i, &(c1, c2, p1)) in segs.iter().enumerate() {
            let p0 = pts[i];
            let y_lo = p0.1.min(p1.1);
            let y_hi = p0.1.max(p1.1);
            for step in 0..=25 {
                let t = step as f32 / 25.0;
                let u = 1.0 - t;
                let y = u * u * u * p0.1
                    + 3.0 * u * u * t * c1.1
                    + 3.0 * u * t * t * c2.1
                    + t * t * t * p1.1;
                assert!(
                    y >= y_lo - 1e-4 && y <= y_hi + 1e-4,
                    "seg {i} t={t} y={y} escaped [{y_lo}, {y_hi}]"
                );
            }
        }

        // Flat zero run (index 4 -> 5) must stay dead-flat on baseline.
        assert!((segs[4].0.1 - pts[4].1).abs() < 1e-5);
        assert!((segs[4].1.1 - pts[5].1).abs() < 1e-5);
    }
}
