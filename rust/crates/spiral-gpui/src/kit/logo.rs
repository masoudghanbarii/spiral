//! The Spiral logo as the Kite frames draw it: the spiral over a thin square
//! outline on a dark rounded square. One color, no glow.

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, outline, point, rgb, size, BorderStyle, Bounds, LineCap, LineJoin,
    PathBuilder, PathStyle, Pixels, StrokeOptions, Window,
};

use crate::look::px;
use crate::theme::{LOGO_GROUND, LOGO_MARK, LOGO_SQUARE};

/// The logo at one of the sizes the frames draw. The frames do not scale one
/// drawing: the large one is thinner for its size.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Drawing {
    size: f32,
    radius: f32,
    /// The outline's left, top, width and line.
    square: (f32, f32, f32, f32),
    /// The spiral's left and top, and how many of its own units fill a pixel.
    spiral: (f32, f32, f32),
    /// The corner of the spiral's own space that stands at its left and top.
    corner: (f32, f32),
    /// The spiral's line, in its own units.
    line: f32,
}

const MARK: Drawing = Drawing {
    size: 24.0,
    radius: 3.93,
    square: (3.93, 3.82, 16.36, 0.38),
    spiral: (-0.14, 3.01, 417.0 / 22.75),
    corner: (-2.5, 55.2),
    line: 20.0,
};

const LARGE: Drawing = Drawing {
    size: 76.0,
    radius: 12.44,
    square: (12.44, 12.09, 51.82, 0.52),
    spiral: (0.52, 10.48, 406.0 / 70.13),
    corner: (3.0, 60.7),
    line: 9.0,
};

/// The logo beside text and on buttons, 24px.
pub fn mark() -> impl IntoElement {
    drawing(MARK)
}

/// The logo on its own page, 76px.
pub fn large() -> impl IntoElement {
    drawing(LARGE)
}

fn drawing(logo: Drawing) -> impl IntoElement {
    div().flex_shrink_0().size(px(logo.size)).child(
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| logo.paint(bounds, window),
        )
        .size_full(),
    )
}

impl Drawing {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window) {
        window.paint_quad(fill(bounds, rgb(LOGO_GROUND)).corner_radii(px(self.radius)));
        let (left, top, width, line) = self.square;
        let square = Bounds::new(
            bounds.origin + point(px(left), px(top)),
            size(px(width), px(width)),
        );
        window.paint_quad(
            outline(square, rgb(LOGO_SQUARE), BorderStyle::Solid).border_widths(px(line)),
        );
        let options = StrokeOptions {
            line_width: self.line / self.spiral.2,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..StrokeOptions::default()
        };
        let mut path =
            PathBuilder::stroke(px(options.line_width)).with_style(PathStyle::Stroke(options));
        for (step, at) in SPIRAL.iter().enumerate() {
            let (x, y) = self.at(*at);
            let to = bounds.origin + point(px(x), px(y));
            if step == 0 {
                path.move_to(to);
            } else {
                path.line_to(to);
            }
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, rgb(LOGO_MARK));
        }
    }

    /// A point of the spiral, from the logo's top left.
    fn at(self, (x, y): (f32, f32)) -> (f32, f32) {
        let (left, top, units) = self.spiral;
        (
            left + (x - self.corner.0) / units,
            top + (y - self.corner.1) / units,
        )
    }
}

/// The spiral's points in its own space, from the core to the tip, as the
/// frame's vector has them.
#[rustfmt::skip]
const SPIRAL: [(f32, f32); 241] = [
    (236.0, 219.4), (236.7, 220.0), (237.4, 220.6), (238.1, 221.4), (238.8, 222.2), (239.3, 223.1),
    (239.9, 224.2), (240.3, 225.3), (240.6, 226.5), (240.8, 227.7), (241.0, 229.1), (241.0, 230.5),
    (240.8, 231.9), (240.6, 233.3), (240.1, 234.8), (239.6, 236.3), (238.9, 237.7), (238.1, 239.2),
    (237.1, 240.6), (235.9, 241.9), (234.7, 243.3), (233.2, 244.5), (231.7, 245.6), (230.0, 246.7),
    (228.2, 247.6), (226.3, 248.4), (224.2, 249.1), (222.1, 249.6), (219.9, 250.0), (217.6, 250.2),
    (215.2, 250.2), (212.8, 250.0), (210.3, 249.7), (207.9, 249.1), (205.4, 248.3), (202.9, 247.4),
    (200.5, 246.2), (198.1, 244.8), (195.7, 243.3), (193.5, 241.5), (191.3, 239.5), (189.3, 237.3),
    (187.4, 234.9), (185.6, 232.4), (184.0, 229.7), (182.6, 226.8), (181.3, 223.8), (180.3, 220.6),
    (179.5, 217.3), (178.9, 213.9), (178.5, 210.4), (178.5, 206.8), (178.6, 203.2), (179.1, 199.5),
    (179.8, 195.8), (180.8, 192.2), (182.0, 188.5), (183.6, 184.9), (185.4, 181.4), (187.5, 177.9),
    (189.9, 174.6), (192.5, 171.3), (195.4, 168.3), (198.6, 165.4), (202.0, 162.7), (205.7, 160.2),
    (209.5, 158.0), (213.6, 156.0), (217.8, 154.3), (222.2, 152.8), (226.8, 151.7), (231.5, 150.9),
    (236.3, 150.3), (241.2, 150.2), (246.1, 150.4), (251.1, 150.9), (256.1, 151.8), (261.1, 153.0),
    (266.0, 154.7), (270.9, 156.7), (275.7, 159.0), (280.3, 161.7), (284.8, 164.8), (289.1, 168.2),
    (293.2, 171.9), (297.1, 176.0), (300.8, 180.3), (304.1, 185.0), (307.2, 189.9), (309.9, 195.1),
    (312.3, 200.5), (314.4, 206.2), (316.0, 212.0), (317.3, 218.0), (318.1, 224.1), (318.6, 230.3),
    (318.5, 236.6), (318.1, 243.0), (317.2, 249.3), (315.9, 255.7), (314.1, 262.0), (311.8, 268.2),
    (309.1, 274.3), (305.9, 280.2), (302.4, 286.0), (298.3, 291.6), (293.9, 296.9), (289.1, 301.9),
    (283.9, 306.7), (278.3, 311.1), (272.4, 315.1), (266.1, 318.8), (259.6, 322.1), (252.8, 324.9),
    (245.8, 327.2), (238.5, 329.1), (231.1, 330.5), (223.5, 331.4), (215.9, 331.7), (208.1, 331.6),
    (200.4, 330.9), (192.6, 329.6), (184.9, 327.8), (177.2, 325.5), (169.7, 322.6), (162.4, 319.2),
    (155.2, 315.2), (148.3, 310.7), (141.6, 305.8), (135.3, 300.3), (129.3, 294.4), (123.7, 288.0),
    (118.5, 281.2), (113.8, 274.0), (109.5, 266.5), (105.7, 258.6), (102.4, 250.4), (99.7, 241.9),
    (97.6, 233.2), (96.1, 224.4), (95.2, 215.4), (94.9, 206.2), (95.2, 197.1), (96.1, 187.9),
    (97.7, 178.7), (100.0, 169.6), (102.8, 160.6), (106.4, 151.7), (110.5, 143.1), (115.2, 134.7),
    (120.6, 126.6), (126.5, 118.9), (133.0, 111.5), (140.1, 104.6), (147.6, 98.1), (155.6, 92.0),
    (164.1, 86.6), (172.9, 81.7), (182.2, 77.3), (191.8, 73.6), (201.7, 70.6), (211.8, 68.2),
    (222.1, 66.5), (232.6, 65.5), (243.2, 65.2), (253.8, 65.7), (264.5, 66.9), (275.1, 68.8),
    (285.6, 71.5), (296.0, 74.9), (306.1, 79.0), (316.1, 83.9), (325.7, 89.4), (334.9, 95.7),
    (343.8, 102.5), (352.3, 110.1), (360.2, 118.2), (367.6, 126.9), (374.4, 136.1), (380.7, 145.9),
    (386.2, 156.1), (391.1, 166.7), (395.3, 177.7), (398.7, 189.0), (401.4, 200.6), (403.2, 212.3),
    (404.3, 224.3), (404.5, 236.4), (403.9, 248.5), (402.5, 260.6), (400.3, 272.7), (397.2, 284.6),
    (393.3, 296.4), (388.5, 307.9), (383.0, 319.1), (376.6, 330.0), (369.5, 340.5), (361.7, 350.5),
    (353.1, 360.0), (343.9, 368.9), (334.1, 377.2), (323.6, 384.9), (312.6, 391.9), (301.1, 398.1),
    (289.1, 403.6), (276.7, 408.2), (263.9, 412.1), (250.9, 415.0), (237.6, 417.1), (224.2, 418.2),
    (210.6, 418.5), (197.0, 417.8), (183.4, 416.1), (169.9, 413.6), (156.6, 410.1), (143.4, 405.6),
    (130.5, 400.3), (118.0, 394.1), (105.8, 386.9), (94.1, 379.0), (83.0, 370.2), (72.4, 360.6),
    (62.4, 350.3), (53.1, 339.3), (44.6, 327.6), (36.9, 315.3), (29.9, 302.4), (23.9, 289.1),
    (18.7, 275.3), (14.5, 261.1), (11.2, 246.6), (9.0, 231.9), (7.7, 216.9), (7.5, 201.9),
    (8.3, 186.8), (10.1, 171.7), (13.0, 156.7), (16.9, 141.9), (21.8, 127.3), (27.7, 113.1),
    (34.6, 99.2),
];

#[cfg(test)]
mod tests {
    use super::{LARGE, MARK, SPIRAL};

    #[test]
    fn the_spiral_stays_inside_the_logo() {
        for logo in [MARK, LARGE] {
            let edge = logo.line / logo.spiral.2 / 2.0;
            for point in SPIRAL {
                let (x, y) = logo.at(point);
                assert!(x >= edge - 0.2 && x <= logo.size - edge + 0.2, "x {x}");
                assert!(y >= edge && y <= logo.size - edge, "y {y}");
            }
        }
    }
}
