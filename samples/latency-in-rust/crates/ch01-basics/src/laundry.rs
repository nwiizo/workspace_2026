//! Washing (W) and drying (D) loads of laundry, in minutes.
//!
//! Section 1.5 compares a serial schedule (figure 1.2) with a pipelined one
//! (figure 1.3). [`Schedule::UnboundedBasket`] adds a third case the book does
//! not draw: a washer that never waits for the dryer.

/// How the washer decides when to start the next load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    /// Wash and dry one load before washing the next (figure 1.2).
    Serial,
    /// The washer holds wet clothes until the dryer is free, then starts the
    /// next load (figure 1.3).
    Pipelined,
    /// The washer keeps going; washed loads wait in a basket for the dryer.
    UnboundedBasket,
}

impl Schedule {
    pub const ALL: [Self; 3] = [Self::Serial, Self::Pipelined, Self::UnboundedBasket];

    pub fn name(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Pipelined => "pipelined",
            Self::UnboundedBasket => "unbounded basket",
        }
    }
}

/// Timeline of one load, in minutes from the first wash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Load {
    pub wash_start: u32,
    pub dry_start: u32,
    pub done: u32,
}

impl Load {
    /// Time from putting dirty clothes in the washer to taking them out dry.
    pub fn latency(&self) -> u32 {
        self.done - self.wash_start
    }
}

/// Runs `loads` loads through one washer and one dryer.
pub fn simulate(schedule: Schedule, wash: u32, dry: u32, loads: usize) -> Vec<Load> {
    let mut timeline: Vec<Load> = Vec::with_capacity(loads);
    for _ in 0..loads {
        let previous = timeline.last();
        let wash_start = match (schedule, previous) {
            (_, None) => 0,
            (Schedule::Serial, Some(prev)) => prev.done,
            // The washer is free once the previous load has moved into the dryer.
            (Schedule::Pipelined, Some(prev)) => prev.dry_start,
            (Schedule::UnboundedBasket, Some(prev)) => prev.wash_start + wash,
        };
        let washed = wash_start + wash;
        let dry_start = previous.map_or(washed, |prev| washed.max(prev.done));
        timeline.push(Load {
            wash_start,
            dry_start,
            done: dry_start + dry,
        });
    }
    timeline
}

/// Minutes between consecutive completions after the first load.
pub fn completion_interval(timeline: &[Load]) -> Option<u32> {
    let [.., before_last, last] = timeline else {
        return None;
    };
    Some(last.done - before_last.done)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WASH: u32 = 30;
    const DRY: u32 = 60;

    fn latencies(timeline: &[Load]) -> Vec<u32> {
        timeline.iter().map(Load::latency).collect()
    }

    #[test]
    fn serial_schedule_matches_figure_1_2() {
        let timeline = simulate(Schedule::Serial, WASH, DRY, 3);
        assert_eq!(latencies(&timeline), [90, 90, 90]);
        assert_eq!(timeline.last().map(|load| load.done), Some(270));
        assert_eq!(completion_interval(&timeline), Some(90));
    }

    #[test]
    fn pipelined_schedule_matches_figure_1_3() {
        let timeline = simulate(Schedule::Pipelined, WASH, DRY, 4);
        // The first load never waits for the dryer; later loads wait 30 minutes.
        assert_eq!(latencies(&timeline), [90, 120, 120, 120]);
        // Four loads finish in the time the serial schedule finishes three.
        assert_eq!(timeline.last().map(|load| load.done), Some(270));
        assert_eq!(completion_interval(&timeline), Some(60));
    }

    #[test]
    fn unbounded_basket_grows_latency_without_raising_throughput() {
        let timeline = simulate(Schedule::UnboundedBasket, WASH, DRY, 5);
        assert_eq!(latencies(&timeline), [90, 120, 150, 180, 210]);
        assert_eq!(completion_interval(&timeline), Some(60));
    }

    #[test]
    fn faster_dryer_moves_the_bottleneck_to_the_washer() {
        let timeline = simulate(Schedule::Pipelined, 60, 30, 3);
        assert_eq!(latencies(&timeline), [90, 90, 90]);
        assert_eq!(completion_interval(&timeline), Some(60));
    }
}
