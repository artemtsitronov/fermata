//! Drawing the network on the map.

use crate::data::{Kind, MapData, RouteData, line_order};
use crate::matching::Point;
use eframe::egui::{Color32, FontId, Pos2, Rect, Response, Shape, Stroke, StrokeKind, Ui, vec2};
use std::collections::{BTreeSet, HashMap, HashSet};
use walkers::{MapMemory, Plugin, Projector, lon_lat};

const TRAM: Color32 = Color32::from_rgb(200, 60, 45);
const BUS: Color32 = Color32::from_rgb(50, 85, 150);
const METRO: Color32 = Color32::from_rgb(150, 40, 140);
const EXTRAURBAN: Color32 = Color32::from_rgb(40, 130, 100);

// colors for the picked lines, in the order they are picked
pub const HIGHLIGHTS: [Color32; 6] = [
    Color32::from_rgb(230, 25, 75),
    Color32::from_rgb(0, 130, 200),
    Color32::from_rgb(245, 130, 48),
    Color32::from_rgb(60, 180, 75),
    Color32::from_rgb(145, 30, 180),
    Color32::from_rgb(0, 150, 150),
];

pub fn base_color(route: &RouteData) -> Color32 {
    match route.kind {
        Kind::Tram => TRAM,
        Kind::Metro => METRO,
        _ if route.extraurban => EXTRAURBAN,
        _ => BUS,
    }
}

/// A position on the flat (Web Mercator) world map, both axes 0 to 1. Working
/// with these, putting a point on screen is just a multiplication.
type World = (f64, f64);

fn world((lon, lat): Point) -> World {
    let lat = lat.to_radians();
    (
        (lon + 180.0) / 360.0,
        (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0,
    )
}

/// One meter around Turin, in world units.
const METER: f64 = 1.0 / 28_300_000.0;

// three levels of detail, from zoomed in to zoomed out
const TOLERANCE: [f64; 3] = [1.0, 6.0, 25.0]; // how far a simplified line may stray
const SAME_STREET: [f64; 3] = [4.0, 12.0, 40.0]; // closer than this is drawn once
const LEVELS: usize = 3;

fn level(zoom: f32) -> usize {
    if zoom >= 15.0 {
        0
    } else if zoom >= 13.0 {
        1
    } else {
        2
    }
}

/// Drops points that barely change the shape of a line.
fn simplify(line: &[World], tolerance: f64) -> Vec<World> {
    if line.len() < 3 {
        return line.to_vec();
    }
    let mut keep = vec![false; line.len()];
    keep[0] = true;
    keep[line.len() - 1] = true;
    let mut todo = vec![(0, line.len() - 1)];

    while let Some((first, last)) = todo.pop() {
        let (a, b) = (line[first], line[last]);
        let (x, y) = (b.0 - a.0, b.1 - a.1);
        let mut worst = (0.0, first);
        for (i, p) in line.iter().enumerate().take(last).skip(first + 1) {
            let t =
                (((p.0 - a.0) * x + (p.1 - a.1) * y) / (x * x + y * y).max(1e-30)).clamp(0.0, 1.0);
            let off = (p.0 - a.0 - x * t).hypot(p.1 - a.1 - y * t);
            if off > worst.0 {
                worst = (off, i);
            }
        }
        if worst.0 > tolerance {
            keep[worst.1] = true;
            todo.push((first, worst.1));
            todo.push((worst.1, last));
        }
    }

    line.iter()
        .zip(keep)
        .filter_map(|(&p, k)| k.then_some(p))
        .collect()
}

/// Remembers where lines were already drawn, to draw each street only once.
struct Covered {
    cells: HashSet<(i32, i32)>,
    size: f64,
}

impl Covered {
    fn new(size: f64) -> Self {
        Self {
            cells: HashSet::new(),
            size,
        }
    }

    /// Cells along a segment.
    fn walk(&self, a: World, b: World) -> impl Iterator<Item = (i32, i32)> {
        let size = self.size;
        let steps = ((b.0 - a.0).hypot(b.1 - a.1) / (size / 2.0))
            .ceil()
            .max(1.0) as usize;
        (0..=steps).map(move |i| {
            let t = i as f64 / steps as f64;
            (
                ((a.0 + (b.0 - a.0) * t) / size) as i32,
                ((a.1 + (b.1 - a.1) * t) / size) as i32,
            )
        })
    }

    /// The parts of a line not covered yet.
    fn add(&mut self, line: &[World]) -> Vec<Vec<World>> {
        let mut runs = Vec::new();
        let mut run: Vec<World> = Vec::new();

        for pair in line.windows(2) {
            let seen = self.walk(pair[0], pair[1]).all(|(x, y)| {
                (-1..=1).any(|dx| (-1..=1).any(|dy| self.cells.contains(&(x + dx, y + dy))))
            });
            if !seen {
                if run.is_empty() {
                    run.push(pair[0]);
                }
                run.push(pair[1]);
            } else if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
        }
        if !run.is_empty() {
            runs.push(run);
        }

        // marked only now, or a line would hide its own next segment
        for pair in line.windows(2) {
            let cells: Vec<_> = self.walk(pair[0], pair[1]).collect();
            self.cells.extend(cells);
        }

        runs
    }
}

fn distance_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(0.0001)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

/// Moves a line sideways, to the same side whichever way the line runs.
fn shifted(points: &[Pos2], offset: f32) -> Vec<Pos2> {
    (0..points.len())
        .map(|i| {
            let before = points[i.saturating_sub(1)];
            let after = points[(i + 1).min(points.len() - 1)];
            let direction = (after - before).normalized();
            let mut side = vec2(-direction.y, direction.x);
            if side.x + side.y * 0.2 < 0.0 {
                side = -side;
            }
            points[i] + side * offset
        })
        .collect()
}

/// A piece of a path, with its bounding box for quick skipping.
#[derive(Clone)]
struct Piece {
    points: Vec<World>,
    min: World,
    max: World,
}

/// Cuts a line into short pieces, so off screen parts cost nothing.
fn cut(line: &[World]) -> impl Iterator<Item = Piece> {
    (0..line.len().saturating_sub(1))
        .step_by(32)
        .map(move |start| {
            let points = line[start..line.len().min(start + 33)].to_vec();
            let mut min = points[0];
            let mut max = points[0];
            for &(x, y) in &points {
                min = (min.0.min(x), min.1.min(y));
                max = (max.0.max(x), max.1.max(y));
            }
            Piece { points, min, max }
        })
}

/// Every route's paths, simplified once at startup.
pub struct Geometry {
    routes: Vec<[Vec<Piece>; LEVELS]>,
    stops: Vec<World>,
}

impl Geometry {
    pub fn new(data: &MapData) -> Self {
        let routes = data
            .routes
            .iter()
            .map(|route| {
                let lines: Vec<Vec<World>> = route
                    .lines
                    .iter()
                    .map(|l| l.iter().map(|&p| world(p)).collect())
                    .collect();

                std::array::from_fn(|level| {
                    // variants of a route mostly overlap
                    let mut covered = Covered::new(SAME_STREET[level] * METER);
                    lines
                        .iter()
                        .flat_map(|line| covered.add(&simplify(line, TOLERANCE[level] * METER)))
                        .flat_map(|run| cut(&run).collect::<Vec<_>>())
                        .collect()
                })
            })
            .collect();

        Self {
            routes,
            stops: data.stops.iter().map(|s| world(s.pos)).collect(),
        }
    }
}

/// What is drawn for the lines that are switched on.
pub struct Network {
    base: [Vec<(Color32, Piece)>; LEVELS], // every street once, trams on top
    spots: Vec<(World, Vec<usize>)>,       // label places, busiest first
    visible: Vec<bool>,
}

impl Network {
    pub fn new(data: &MapData, geometry: &Geometry, visible: &[bool]) -> Self {
        let routes = &data.routes;
        let mut order: Vec<usize> = (0..routes.len()).filter(|&r| visible[r]).collect();
        // trams claim their streets first, so those come out red
        order.sort_by_key(|&r| routes[r].kind != Kind::Tram);

        let base = std::array::from_fn(|level| {
            let mut covered = Covered::new(SAME_STREET[level] * METER);
            let mut base = Vec::new();
            for &r in &order {
                let color = base_color(&routes[r]);
                for piece in &geometry.routes[r][level] {
                    for run in covered.add(&piece.points) {
                        base.extend(cut(&run).map(|p| (color, p)));
                    }
                }
            }
            base.reverse();
            base
        });

        // squares of about 200 meters, for the labels
        let mut cells: HashMap<(i32, i32), (World, BTreeSet<usize>)> = HashMap::new();
        for &r in &order {
            for piece in &geometry.routes[r][0] {
                for pair in piece.points.windows(2) {
                    let size = 200.0 * METER;
                    let steps = ((pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1) / size)
                        .ceil()
                        .max(1.0);
                    for i in 0..steps as usize {
                        let t = i as f64 / steps;
                        let at = (
                            pair[0].0 + (pair[1].0 - pair[0].0) * t,
                            pair[0].1 + (pair[1].1 - pair[0].1) * t,
                        );
                        cells
                            .entry(((at.0 / size) as i32, (at.1 / size) as i32))
                            .or_insert_with(|| (at, BTreeSet::new()))
                            .1
                            .insert(r);
                    }
                }
            }
        }
        let mut spots: Vec<_> = cells.into_iter().collect();
        spots.sort_by_key(|(cell, (_, routes))| (std::cmp::Reverse(routes.len()), *cell));

        Self {
            base,
            spots: spots
                .into_iter()
                .map(|(_, (at, routes))| (at, routes.into_iter().collect()))
                .collect(),
            visible: visible.to_vec(),
        }
    }
}

/// Something clicked on the map.
pub enum Click {
    Line(usize),
    Stop(usize),
}

pub struct Transit<'a> {
    pub data: &'a MapData,
    pub network: &'a Network,
    pub geometry: &'a Geometry,
    pub highlighted: &'a [usize],
    /// The stops of the line being looked at, in order.
    pub route_stops: &'a [u32],
    pub focus_stop: Option<usize>,
    pub click: &'a mut Option<Click>,
}

impl Plugin for Transit<'_> {
    fn run(
        self: Box<Self>,
        ui: &mut Ui,
        response: &Response,
        projector: &Projector,
        map_memory: &MapMemory,
    ) {
        let zoom = map_memory.zoom() as f32;
        let mouse = response.hover_pos();
        let data = self.data;
        let network = self.network;
        let painter = ui.painter().with_clip_rect(response.rect);
        let screen = response.rect.expand(20.0);

        // one reference point from walkers, everything else is relative to it
        let anchor_point = (7.6868, 45.0705);
        let anchor = world(anchor_point);
        let anchor_screen = projector
            .project(lon_lat(anchor_point.0, anchor_point.1))
            .to_pos2();
        let pixels = 256.0 * 2f64.powf(map_memory.zoom());
        let project = |p: World| {
            anchor_screen
                + vec2(
                    ((p.0 - anchor.0) * pixels) as f32,
                    ((p.1 - anchor.1) * pixels) as f32,
                )
        };
        let level = level(zoom);
        let on_screen =
            |p: &Piece| screen.intersects(Rect::from_min_max(project(p.min), project(p.max)));
        // skips points that would land on the same pixels
        let path = |piece: &Piece| {
            let mut points: Vec<Pos2> = Vec::with_capacity(piece.points.len());
            for (i, &p) in piece.points.iter().enumerate() {
                let p = project(p);
                if i + 1 == piece.points.len() || points.last().is_none_or(|q| q.distance(p) > 2.0)
                {
                    points.push(p);
                }
            }
            points
        };

        // fade the background map, so the network stands out
        painter.rect_filled(response.rect, 0.0, Color32::from_white_alpha(120));

        let scale = ((zoom - 10.0) / 5.0).clamp(0.4, 1.3);
        let width = 5.0 * scale;

        for (color, piece) in network.base[level].iter().filter(|(_, p)| on_screen(p)) {
            let color = if self.highlighted.is_empty() {
                *color
            } else {
                color.lerp_to_gamma(Color32::WHITE, 0.65)
            };
            painter.add(Shape::line(path(piece), Stroke::new(width, color)));
        }

        for (lane, &route) in self.highlighted.iter().enumerate() {
            let offset = (lane as f32 - (self.highlighted.len() as f32 - 1.0) / 2.0) * width;
            let color = HIGHLIGHTS[lane % HIGHLIGHTS.len()];
            for piece in self.geometry.routes[route][level]
                .iter()
                .filter(|p| on_screen(p))
            {
                painter.add(Shape::line(
                    shifted(&path(piece), offset),
                    Stroke::new(width, color),
                ));
            }
        }

        // line numbers, never on top of each other
        if zoom >= 14.0 {
            let mut placed: Vec<(Rect, String)> = Vec::new();
            for (spot, spot_routes) in &network.spots {
                let at = project(*spot);
                if !response.rect.contains(at) {
                    continue;
                }
                let routes: Vec<usize> = spot_routes
                    .iter()
                    .copied()
                    .filter(|r| self.highlighted.is_empty() || self.highlighted.contains(r))
                    .collect();
                if routes.is_empty() {
                    continue;
                }

                let mut names: Vec<&str> = routes
                    .iter()
                    .map(|&r| data.routes[r].name.as_str())
                    .collect();
                names.sort_by_key(|n| line_order(n));
                names.dedup();
                let mut text = names[..names.len().min(5)].join(" · ");
                if names.len() > 5 {
                    text += &format!(" +{}", names.len() - 5);
                }

                let color = base_color(&data.routes[routes[0]]);
                let galley =
                    painter.layout_no_wrap(text.clone(), FontId::proportional(11.0), color);
                let badge =
                    Rect::from_center_size(at - vec2(0.0, 14.0), galley.size() + vec2(8.0, 4.0));
                let crowded = placed.iter().any(|(other, label)| {
                    other.expand(40.0).intersects(badge)
                        || (*label == text && other.center().distance(at) < 300.0)
                });
                if crowded {
                    continue;
                }

                painter.rect(
                    badge,
                    4.0,
                    Color32::WHITE,
                    Stroke::new(1.0, color),
                    StrokeKind::Inside,
                );
                painter.galley(badge.min + vec2(4.0, 2.0), galley, color);
                placed.push((badge, text));
            }
        }

        // stops: all visible ones when zoomed in, or those of the open line
        let mut hovered_stop = None;
        let shown: Box<dyn Iterator<Item = usize>> = if !self.route_stops.is_empty() {
            Box::new(self.route_stops.iter().map(|&s| s as usize))
        } else if zoom >= 15.5 {
            Box::new((0..data.stops.len()).filter(|&s| {
                data.stops[s]
                    .routes
                    .iter()
                    .any(|&r| network.visible[r as usize])
            }))
        } else {
            Box::new(std::iter::empty())
        };

        for s in shown.chain(self.focus_stop) {
            let p = project(self.geometry.stops[s]);
            if !response.rect.contains(p) {
                continue;
            }
            let (radius, border) = if self.focus_stop == Some(s) {
                (7.0, Stroke::new(3.0, Color32::BLACK))
            } else {
                (3.5, Stroke::new(1.0, Color32::DARK_GRAY))
            };
            painter.circle(p, radius, Color32::WHITE, border);
            if mouse.is_some_and(|m| m.distance(p) < 8.0) {
                hovered_stop = Some(s);
            }
        }

        // every switched-on route passing under the mouse
        let hovered: Vec<usize> = match mouse {
            Some(m) => (0..data.routes.len())
                .filter(|&r| network.visible[r] || self.highlighted.contains(&r))
                .filter(|&r| {
                    self.geometry.routes[r][level]
                        .iter()
                        .filter(|p| {
                            Rect::from_min_max(project(p.min), project(p.max))
                                .expand(8.0)
                                .contains(m)
                        })
                        .any(|p| {
                            path(p)
                                .windows(2)
                                .any(|w| distance_to_segment(m, w[0], w[1]) < 7.0)
                        })
                })
                .collect(),
            None => Vec::new(),
        };

        if response.clicked() {
            if let Some(s) = hovered_stop {
                *self.click = Some(Click::Stop(s));
            } else if let Some(&r) = hovered.first() {
                *self.click = Some(Click::Line(r));
            }
        }

        if hovered_stop.is_none() && hovered.is_empty() {
            return;
        }

        response.clone().on_hover_ui_at_pointer(|ui| {
            if let Some(s) = hovered_stop {
                let stop = &data.stops[s];
                ui.strong(&stop.name);
                ui.label(format!("ID: {}", stop.id));
                let names: Vec<&str> = stop
                    .routes
                    .iter()
                    .map(|&r| data.routes[r as usize].name.as_str())
                    .collect();
                ui.label(format!("Lines: {}", names.join(", ")));
            } else {
                for &r in &hovered {
                    let route = &data.routes[r];
                    ui.colored_label(
                        base_color(route),
                        format!("{:?} {} {}", route.kind, route.name, route.long_name),
                    );
                }
            }
        });
    }
}
