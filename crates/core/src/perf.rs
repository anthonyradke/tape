//! The performance test: a GPU load stands in for a game while tape runs with replay off, then on
//! the main monitor, then with each other monitor added. What the load loses at each step is what
//! a game held back by the GPU would lose. This is the part that needs no Windows: the numbers
//! the load reports, and the report made from every step.

use serde::{Deserialize, Serialize};

/// What one run of the load measured.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LoadResult {
    /// Frames of the load finished per second.
    pub fps: f64,
    /// Shader work per frame. The first step finds it, and the later ones reuse it so every step
    /// runs the same load.
    pub loops: u32,
    pub width: u32,
    pub height: u32,
    /// Average use of the GPU's busiest 3D engine and video encoder, in percent, from Windows'
    /// GPU counters. None where they couldn't be read.
    pub gpu_3d: Option<f64>,
    pub gpu_encode: Option<f64>,
    /// The share of those that was tape's engine process.
    pub tape_3d: Option<f64>,
    pub tape_encode: Option<f64>,
}

/// One monitor tape captured during a step.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capture {
    pub name: String,
    /// Capture ticks per second, including repeats held in replay.
    pub fps: f64,
    pub dropped: u64,
    pub late: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub name: String,
    pub load: Result<LoadResult, String>,
    /// Empty for the step with replay off.
    pub capture: Vec<Capture>,
}

/// Capture this far under the frame rate set counts as not keeping up.
const KEEPING_UP: f64 = 0.95;

fn percent(value: Option<f64>) -> String {
    value.map_or("-".into(), |v| format!("{:.0}%", v.clamp(0.0, 100.0)))
}

/// The report the Settings button shows. `intro` names the app version, GPU and settings;
/// `target_fps` is the frame rate capture is set to.
pub fn report(intro: &str, target_fps: u32, steps: &[Step]) -> String {
    let mut out = format!("{intro}\n\n");
    let base = steps.first().and_then(|s| s.load.as_ref().ok()).map(|l| l.fps).filter(|f| *f > 0.0);
    if let Some(load) = steps.iter().find_map(|s| s.load.as_ref().ok()) {
        out += &format!("A GPU load at {}x{} stands in for a game that keeps the GPU busy.\n\n", load.width, load.height);
    }
    out += &format!("{:<18}{:>9}{:>9}{:>8}{:>9}{:>14}\n", "", "Load fps", "Change", "GPU 3D", "Encoder", "tape 3D/enc");
    for step in steps {
        match &step.load {
            Ok(l) => {
                let change = match base {
                    Some(b) if !std::ptr::eq(step, &steps[0]) => format!("{:+.1}%", (l.fps / b - 1.0) * 100.0),
                    _ => "-".into(),
                };
                let tape = if l.tape_3d.is_none() && l.tape_encode.is_none() { "-".into() } else { format!("{} / {}", percent(l.tape_3d), percent(l.tape_encode)) };
                out += &format!("{:<18}{:>9.1}{:>9}{:>8}{:>9}{:>14}\n", step.name, l.fps, change, percent(l.gpu_3d), percent(l.gpu_encode), tape);
            }
            Err(e) => out += &format!("{:<18}failed: {e}\n", step.name),
        }
    }

    out += "\nCapture\n";
    for step in steps.iter().filter(|s| !s.capture.is_empty()) {
        let monitors: Vec<String> = step
            .capture
            .iter()
            .map(|c| {
                let mut line = format!("{} {:.0} fps", c.name, c.fps);
                if c.dropped > 0 {
                    line += &format!(", {} dropped", c.dropped);
                }
                if c.late > 0 {
                    line += &format!(", {} slow", c.late);
                }
                line
            })
            .collect();
        out += &format!("  {:<16}{}\n", step.name, monitors.join("; "));
    }

    out += "\n";
    out += &summary(target_fps, steps, base);
    out += "\nA game that's held back by the CPU or a frame cap rather than the GPU loses less than the load does.\n";
    out
}

/// What the numbers come to, in a sentence or two.
fn summary(target_fps: u32, steps: &[Step], base: Option<f64>) -> String {
    let mut out = String::new();
    let fps = |i: usize| steps.get(i).and_then(|s| s.load.as_ref().ok()).map(|l| l.fps);
    if let (Some(base), Some(main)) = (base, fps(1)) {
        out += &format!("Replay of the main monitor costs the load {:.1}% of its frame rate.", (1.0 - main / base) * 100.0);
        let last = steps.len() - 1;
        if last >= 2 {
            if let Some(all) = fps(last) {
                let each = (main - all) / base / (last - 1) as f64 * 100.0;
                out += &format!(" Each other monitor kept adds about {each:.1}% more.");
            }
        }
        out += "\n";
    }
    let behind: Vec<String> = steps
        .iter()
        .flat_map(|s| s.capture.iter().map(move |c| (s, c)))
        .filter(|(_, c)| c.dropped > 0 || c.fps < target_fps as f64 * KEEPING_UP)
        .map(|(s, c)| format!("{} ({})", c.name, s.name))
        .collect();
    if behind.is_empty() && steps.iter().any(|s| !s.capture.is_empty()) {
        out += &format!("Capture kept up at {target_fps} fps throughout.\n");
    } else if !behind.is_empty() {
        out += &format!("Capture fell short of {target_fps} fps for {}. Clips from it would stutter under a load like this.\n", behind.join(", "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, fps: f64, capture: &[(&str, f64, u64)]) -> Step {
        let load = LoadResult { fps, loops: 64, width: 2560, height: 1440, gpu_3d: Some(99.4), gpu_encode: Some(capture.len() as f64 * 9.0), tape_3d: Some(3.0), tape_encode: None };
        let capture = capture.iter().map(|(n, f, d)| Capture { name: n.to_string(), fps: *f, dropped: *d, late: 0 }).collect();
        Step { name: name.into(), load: Ok(load), capture }
    }

    #[test]
    fn the_report_gives_each_step_against_the_first() {
        let steps = vec![
            step("Replay off", 200.0, &[]),
            step("Main monitor", 196.0, &[("Monitor 1", 60.0, 0)]),
            step("+ Monitor 2", 192.0, &[("Monitor 1", 60.0, 0), ("Monitor 2", 59.8, 0)]),
            step("+ Monitor 3", 188.0, &[("Monitor 1", 60.0, 0), ("Monitor 2", 59.9, 0), ("Monitor 3", 60.0, 0)]),
        ];
        let text = report("tape 1.0, RTX", 60, &steps);
        assert!(text.contains("at 2560x1440"), "{text}");
        assert!(text.contains("-2.0%") && text.contains("-6.0%"), "{text}");
        assert!(text.contains("costs the load 2.0%"), "{text}");
        assert!(text.contains("adds about 2.0% more"), "{text}");
        assert!(text.contains("Capture kept up at 60 fps"), "{text}");
        assert!(text.contains("3% / -"), "{text}");
    }

    #[test]
    fn capture_that_drops_frames_is_called_out_and_a_failed_step_says_why() {
        let mut steps = vec![step("Replay off", 200.0, &[]), step("Main monitor", 190.0, &[("Monitor 1", 52.0, 40)])];
        steps.push(Step { name: "+ Monitor 2".into(), load: Err("the load crashed".into()), capture: vec![] });
        let text = report("x", 60, &steps);
        assert!(text.contains("fell short of 60 fps for Monitor 1 (Main monitor)"), "{text}");
        assert!(text.contains("+ Monitor 2       failed: the load crashed"), "{text}");
        assert!(!text.contains("adds about"), "{text}");
    }
}
