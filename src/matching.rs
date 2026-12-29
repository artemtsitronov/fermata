//! Snaps GTFS shapes onto OpenStreetMap streets (a hidden Markov model:
//! each shape point picks a nearby street, and the picks must be drivable).

use rayon::prelude::*;
use serde::Deserialize;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap, HashMap, HashSet, hash_map::DefaultHasher},
    error::Error,
    fs,
    hash::{Hash, Hasher},
    io::BufReader,
    path::Path,
    time::Duration,
};

pub type Point = (f64, f64); // (lon, lat)

const OVERPASS_URL: &str = "https://overpass-api.de/api/interpreter";
const SEARCH_RADIUS: f64 = 40.0; // meters from a shape point to its street
const CANDIDATES: usize = 6;
const CELL: f64 = 100.0;

// How much longer a meter feels when a path does something unlikely.
const AGAINST_ONEWAY: f64 = 3.0; // buses do have some contraflow lanes
const SERVICE_ROAD: f64 = 1.4;
const WRONG_MODE: f64 = 4.0; // a bus on tram tracks, or a tram off them

// Cost of giving up on the streets and keeping GTT's own point.
const OFF_ROAD: f64 = 7.0;
const LEAVING_ROAD: f64 = 4.0;

pub fn to_meters((lon, lat): Point) -> Point {
    // good enough around Turin
    (lon * 78_630.0, lat * 111_130.0)
}

fn distance(a: Point, b: Point) -> f64 {
    let (a, b) = (to_meters(a), to_meters(b));
    (b.0 - a.0).hypot(b.1 - a.1)
}

#[derive(Deserialize)]
struct Overpass {
    elements: Vec<Way>,
    remark: Option<String>,
}

#[derive(Deserialize)]
pub struct Way {
    pub nodes: Vec<u64>,
    pub geometry: Vec<LatLon>,
    #[serde(default)]
    pub tags: HashMap<String, String>,
}

#[derive(Deserialize)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

/// Builds a query for only the areas the shapes pass through.
fn query(shapes: &[&[Point]]) -> String {
    const SIZE: f64 = 0.02; // degrees
    let cells: BTreeSet<(i64, i64)> = shapes
        .iter()
        .flat_map(|s| s.iter())
        .map(|&(lon, lat)| ((lat / SIZE).floor() as i64, (lon / SIZE).floor() as i64))
        .collect();

    // join neighbouring cells of a row into one box
    let mut boxes: Vec<(i64, i64, i64)> = Vec::new();
    for (row, column) in cells {
        match boxes.last_mut() {
            Some((r, _, end)) if *r == row && *end + 1 == column => *end = column,
            _ => boxes.push((row, column, column)),
        }
    }

    let mut query = String::from("[out:json][timeout:600][maxsize:1073741824];(");
    for (row, start, end) in boxes {
        let area = format!(
            "({:.4},{:.4},{:.4},{:.4})",
            row as f64 * SIZE - 0.001,
            start as f64 * SIZE - 0.001,
            (row + 1) as f64 * SIZE + 0.001,
            (end + 1) as f64 * SIZE + 0.001
        );
        query += &format!(
            "way[highway~\"^(motorway|trunk|primary|secondary|tertiary|unclassified|residential|living_street|service|busway|bus_guideway|pedestrian|road|.*_link)$\"][service!~\"parking_aisle|driveway\"]{area};way[railway=tram]{area};"
        );
    }
    query + ");out body geom qt;"
}

const MATCHES: &str = "matched-v1.bin";

/// Downloads the streets, or reuses the copy from the last 30 days.
pub fn load_ways(dir: &Path, shapes: &[&[Point]]) -> Result<Vec<Way>, Box<dyn Error>> {
    let path = dir.join("osm.json");
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(30 * 24 * 60 * 60));

    if !fresh {
        println!("Downloading streets from OpenStreetMap...");
        let response = ureq::post(OVERPASS_URL)
            .header("User-Agent", "fermata/0.1")
            .send_form([("data", query(shapes).as_str())])?;
        let part = dir.join("osm.json.part");
        let mut file = fs::File::create(&part)?;
        std::io::copy(&mut response.into_body().into_reader(), &mut file)?;
        fs::rename(&part, &path)?;
        // new streets, so old matches are out of date
        let _ = fs::remove_file(dir.join(MATCHES));
    }

    let parsed: Overpass = serde_json::from_reader(BufReader::new(fs::File::open(&path)?))?;

    // Overpass reports running out of time or memory inside a normal answer
    if let Some(remark) = parsed.remark {
        fs::remove_file(&path)?;
        return Err(format!("Overpass: {remark}").into());
    }

    Ok(parsed.elements)
}

#[derive(Clone, Copy)]
struct Segment {
    a: u32,
    b: u32,
    length: f64,
    rail: bool,
    oneway: i8, // 1: only a to b, -1: only b to a, 0: both
    service: bool,
}

impl Segment {
    /// How unlikely it is to drive along this segment, per meter.
    fn factor(&self, forward: bool, tram: bool) -> f64 {
        let mut factor = 1.0;
        if (self.oneway == 1 && !forward) || (self.oneway == -1 && forward) {
            factor *= AGAINST_ONEWAY;
        }
        if self.service {
            factor *= SERVICE_ROAD;
        }
        if self.rail != tram {
            factor *= WRONG_MODE;
        }
        factor
    }
}

pub struct Roads {
    nodes: Vec<Point>,
    segments: Vec<Segment>,
    neighbours: Vec<Vec<u32>>, // segments touching each node
    grid: HashMap<(i64, i64), Vec<u32>>,
}

/// Where a shape point might really be.
#[derive(Clone, Copy)]
struct Candidate {
    segment: Option<u32>, // None: not on any street
    t: f64,               // where along the segment, 0 to 1
    at: Point,
    cost: f64, // how badly it fits the shape point
}

/// The cheapest way to a node: its cost, real length and the node before.
#[derive(Clone, Copy)]
struct Reached {
    cost: f64,
    length: f64,
    before: Option<u32>,
}

/// A way from one candidate to another.
struct Drive {
    cost: f64,
    length: f64,
    last: Option<u32>, // the node it arrives through
}

impl Roads {
    pub fn new(ways: &[Way]) -> Self {
        let mut roads = Roads {
            nodes: Vec::new(),
            segments: Vec::new(),
            neighbours: Vec::new(),
            grid: HashMap::new(),
        };
        let mut ids: HashMap<u64, u32> = HashMap::new();
        let mut seen = HashSet::new();

        for way in ways {
            let tag = |key: &str| way.tags.get(key).map(String::as_str);
            let rail = tag("railway") == Some("tram");
            let service = tag("highway") == Some("service");
            let oneway = match tag("oneway") {
                Some("yes" | "1" | "true") => 1,
                Some("-1") => -1,
                Some(_) => 0,
                None => i8::from(tag("junction") == Some("roundabout")),
            };
            let mut previous = None;

            for (&id, at) in way.nodes.iter().zip(&way.geometry) {
                let node = *ids.entry(id).or_insert_with(|| {
                    roads.nodes.push((at.lon, at.lat));
                    roads.neighbours.push(Vec::new());
                    roads.nodes.len() as u32 - 1
                });

                if let Some(a) = previous.replace(node)
                    && a != node
                    && seen.insert((a.min(node), a.max(node), rail))
                {
                    let length = distance(roads.nodes[a as usize], roads.nodes[node as usize]);
                    roads.add(Segment {
                        a,
                        b: node,
                        length,
                        rail,
                        oneway,
                        service,
                    });
                }
            }
        }

        roads
    }

    fn add(&mut self, segment: Segment) {
        let index = self.segments.len() as u32;
        self.neighbours[segment.a as usize].push(index);
        self.neighbours[segment.b as usize].push(index);

        let a = to_meters(self.nodes[segment.a as usize]);
        let b = to_meters(self.nodes[segment.b as usize]);
        let cell = |v: f64| (v / CELL).floor() as i64;
        for x in cell(a.0.min(b.0))..=cell(a.0.max(b.0)) {
            for y in cell(a.1.min(b.1))..=cell(a.1.max(b.1)) {
                self.grid.entry((x, y)).or_default().push(index);
            }
        }

        self.segments.push(segment);
    }

    /// Streets near a shape point that run the way the shape is heading.
    fn candidates(&self, point: Point, heading: Point, tram: bool) -> Vec<Candidate> {
        let p = to_meters(point);
        let cell = ((p.0 / CELL).floor() as i64, (p.1 / CELL).floor() as i64);
        let mut nearby = BTreeSet::new();
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(list) = self.grid.get(&(cell.0 + dx, cell.1 + dy)) {
                    nearby.extend(list);
                }
            }
        }

        let mut found: Vec<Candidate> = nearby
            .into_iter()
            .filter_map(|&index| {
                let s = self.segments[index as usize];
                let (pa, pb) = (self.nodes[s.a as usize], self.nodes[s.b as usize]);
                let (a, b) = (to_meters(pa), to_meters(pb));
                let (x, y) = (b.0 - a.0, b.1 - a.1);
                let t = (((p.0 - a.0) * x + (p.1 - a.1) * y) / (x * x + y * y).max(0.01))
                    .clamp(0.0, 1.0);
                let off = (p.0 - a.0 - x * t).hypot(p.1 - a.1 - y * t);
                if off > SEARCH_RADIUS {
                    return None;
                }

                // 1 when the street runs like the shape, -1 when opposite
                let along = (x * heading.0 + y * heading.1) / x.hypot(y).max(0.01);
                let crosswise = 1.0 - along.abs();
                let wrong_way = (s.oneway == 1 && along < -0.5) || (s.oneway == -1 && along > 0.5);

                let cost = 0.5 * (off / 10.0).powi(2)
                    + 4.0 * crosswise
                    + if wrong_way { 2.0 } else { 0.0 }
                    + if s.rail != tram { 2.0 } else { 0.0 };

                Some(Candidate {
                    segment: Some(index),
                    t,
                    at: (pa.0 + (pb.0 - pa.0) * t, pa.1 + (pb.1 - pa.1) * t),
                    cost,
                })
            })
            .collect();

        found.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        found.truncate(CANDIDATES);
        // always possible, so the path never breaks
        found.push(Candidate {
            segment: None,
            t: 0.0,
            at: point,
            cost: OFF_ROAD,
        });
        found
    }

    /// Cheapest paths from a candidate to the nodes around it.
    fn reach(&self, from: Candidate, limit: f64, tram: bool) -> HashMap<u32, Reached> {
        let mut best: HashMap<u32, Reached> = HashMap::new();
        let mut queue = BinaryHeap::new();
        let Some(index) = from.segment else {
            return best;
        };
        let s = self.segments[index as usize];

        for (node, length, forward) in [
            (s.a, from.t * s.length, false),
            (s.b, (1.0 - from.t) * s.length, true),
        ] {
            let cost = length * s.factor(forward, tram);
            best.insert(
                node,
                Reached {
                    cost,
                    length,
                    before: None,
                },
            );
            queue.push((Reverse((cost * 100.0) as u64), node));
        }

        while let Some((Reverse(cm), node)) = queue.pop() {
            let here = best[&node];
            if cm > (here.cost * 100.0) as u64 {
                continue;
            }
            for &index in &self.neighbours[node as usize] {
                let next = self.segments[index as usize];
                let forward = next.a == node;
                let other = if forward { next.b } else { next.a };
                let reached = Reached {
                    cost: here.cost + next.length * next.factor(forward, tram),
                    length: here.length + next.length,
                    before: Some(node),
                };
                if reached.length <= limit && best.get(&other).is_none_or(|r| reached.cost < r.cost)
                {
                    best.insert(other, reached);
                    queue.push((Reverse((reached.cost * 100.0) as u64), other));
                }
            }
        }

        best
    }

    fn drive(
        &self,
        from: Candidate,
        to: Candidate,
        reached: &HashMap<u32, Reached>,
        tram: bool,
    ) -> Option<Drive> {
        let s = self.segments[to.segment? as usize];

        if from.segment == to.segment {
            let length = (to.t - from.t).abs() * s.length;
            return Some(Drive {
                cost: length * s.factor(to.t >= from.t, tram),
                length,
                last: None,
            });
        }

        [
            (s.a, to.t * s.length, true),
            (s.b, (1.0 - to.t) * s.length, false),
        ]
        .into_iter()
        .filter_map(|(node, rest, forward)| {
            let r = reached.get(&node)?;
            Some(Drive {
                cost: r.cost + rest * s.factor(forward, tram),
                length: r.length + rest,
                last: Some(node),
            })
        })
        .min_by(|a, b| a.cost.total_cmp(&b.cost))
    }

    /// Turns one GTT shape into one continuous path along the streets.
    fn match_shape(&self, shape: &[Point], tram: bool) -> Vec<Point> {
        let points = sample(shape);
        if points.len() < 2 {
            return points;
        }
        let limit = |straight: f64| straight * 2.0 + 150.0;

        // forward: the cheapest way to each candidate of each point
        let mut layers: Vec<Vec<Candidate>> = Vec::with_capacity(points.len());
        let mut back: Vec<Vec<usize>> = Vec::with_capacity(points.len());
        let mut cost: Vec<f64> = Vec::new();

        for (i, &point) in points.iter().enumerate() {
            let before = to_meters(points[i.saturating_sub(1)]);
            let after = to_meters(points[(i + 1).min(points.len() - 1)]);
            let (x, y) = (after.0 - before.0, after.1 - before.1);
            let heading = (x / x.hypot(y).max(0.01), y / x.hypot(y).max(0.01));

            let candidates = self.candidates(point, heading, tram);
            let mut next: Vec<f64> = candidates.iter().map(|c| c.cost).collect();
            let mut from_index = vec![0; candidates.len()];

            if let Some(last) = layers.last() {
                let straight = distance(points[i - 1], point);
                let mut best = vec![f64::INFINITY; candidates.len()];

                for (a, &from) in last.iter().enumerate() {
                    let reached = self.reach(from, limit(straight), tram);
                    for (b, &to) in candidates.iter().enumerate() {
                        let step = match (from.segment, to.segment) {
                            (Some(_), Some(_)) => match self.drive(from, to, &reached, tram) {
                                // detours, and meters driven the unlikely way
                                Some(d) => {
                                    ((d.length - straight).abs() + (d.cost - d.length)) / 8.0
                                }
                                None => continue,
                            },
                            (None, None) => 0.0,
                            _ => LEAVING_ROAD,
                        };
                        if cost[a] + step < best[b] {
                            best[b] = cost[a] + step;
                            from_index[b] = a;
                        }
                    }
                }

                for (total, so_far) in next.iter_mut().zip(best) {
                    *total += so_far;
                }
            }

            cost = next;
            layers.push(candidates);
            back.push(from_index);
        }

        // backward: follow the cheapest one
        let mut pick = (0..cost.len())
            .min_by(|&a, &b| cost[a].total_cmp(&cost[b]))
            .unwrap_or(0);
        let mut chosen = vec![layers[0][0]; layers.len()];
        for i in (0..layers.len()).rev() {
            chosen[i] = layers[i][pick];
            pick = back[i][pick];
        }

        // join the choices, filling in the street between them
        let mut path = vec![chosen[0].at];
        for (i, pair) in chosen.windows(2).enumerate() {
            let (from, to) = (pair[0], pair[1]);
            let straight = distance(points[i], points[i + 1]);
            let reached = self.reach(from, limit(straight), tram);
            let mut between = Vec::new();

            if let Some(drive) = self.drive(from, to, &reached, tram) {
                let mut node = drive.last;
                while let Some(n) = node {
                    between.push(self.nodes[n as usize]);
                    node = reached[&n].before;
                }
            }

            for point in between.into_iter().rev().chain([to.at]) {
                push(&mut path, point);
            }
        }

        round_corners(&path)
    }

    /// Matches many shapes, reusing the ones matched on an earlier run.
    pub fn match_all(&self, shapes: &[(&[Point], bool)], dir: &Path) -> Vec<Vec<Point>> {
        let file = dir.join(MATCHES);
        let mut known: HashMap<u64, Vec<Point>> = fs::read(&file)
            .ok()
            .and_then(|bytes| postcard::from_bytes(&bytes).ok())
            .unwrap_or_default();

        let id = |&(shape, tram): &(&[Point], bool)| {
            let mut hasher = DefaultHasher::new();
            tram.hash(&mut hasher);
            for p in shape {
                (p.0.to_bits(), p.1.to_bits()).hash(&mut hasher);
            }
            hasher.finish()
        };

        let new: Vec<(u64, Vec<Point>)> = shapes
            .par_iter()
            .filter(|s| !known.contains_key(&id(s)))
            .map(|s| (id(s), self.match_shape(s.0, s.1)))
            .collect();
        println!("Matched {} new shapes", new.len());
        known.extend(new);

        if let Ok(bytes) = postcard::to_stdvec(&known) {
            let _ = fs::write(&file, bytes);
        }

        shapes.iter().map(|s| known[&id(s)].clone()).collect()
    }
}

/// Adds a point, cutting off any short there-and-back it closes.
fn push(path: &mut Vec<Point>, point: Point) {
    let mut walked = 0.0;
    let mut last = point;
    for i in (0..path.len()).rev() {
        walked += distance(last, path[i]);
        last = path[i];
        if walked > 120.0 {
            break;
        }
        if distance(path[i], point) < 1.5 {
            path.truncate(i + 1);
            return;
        }
    }
    path.push(point);
}

/// Replaces each sharp corner with two points a few meters before and after.
fn round_corners(path: &[Point]) -> Vec<Point> {
    let towards = |from: Point, to: Point| {
        let t = (6.0 / distance(from, to).max(0.01)).min(0.4);
        (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t)
    };

    let mut out = vec![path[0]];
    for w in path.windows(3) {
        out.push(towards(w[1], w[0]));
        out.push(towards(w[1], w[2]));
    }
    if path.len() > 1 {
        out.push(path[path.len() - 1]);
    }
    out
}

/// Spaces shape points 20 to 40 meters apart.
fn sample(shape: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    for (i, &point) in shape.iter().enumerate() {
        let Some(&last) = out.last() else {
            out.push(point);
            continue;
        };
        let gap = distance(last, point);
        if gap < 20.0 && i + 1 < shape.len() {
            continue;
        }
        let pieces = (gap / 40.0).ceil().max(1.0) as usize;
        for k in 1..=pieces {
            let t = k as f64 / pieces as f64;
            out.push((
                last.0 + (point.0 - last.0) * t,
                last.1 + (point.1 - last.1) * t,
            ));
        }
    }
    out
}
