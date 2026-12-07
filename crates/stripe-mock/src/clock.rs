//! The two clocks (spec 11.1). In virtual mode simulated time moves only through `step`,
//! `advance_to` and `settle`. In wall mode it follows real elapsed time multiplied by
//! `speed`, caught up lazily before each request and each handle call; `step`, `advance_to`
//! and `settle` jump it ahead (`anchor`), and it follows real time again from there. While
//! settled it keeps following real time; with activity off and nothing pending, nothing
//! changes as it moves.
//!
//! The only place in the crate that reads the real clock for world time.

use std::time::{Duration, Instant};

use ductkit_stripe_world::{SimTime, World};

use crate::config::{ClockConfig, ClockMode};

pub(crate) struct Clock {
    /// Wall mode: a real instant, the simulated time it maps to, and the speed. `None` in
    /// virtual mode.
    wall: Option<Wall>,
}

struct Wall {
    real: Instant,
    sim: SimTime,
    speed: f64,
}

impl Clock {
    /// A clock whose simulated time is `now` at this instant.
    pub(crate) fn new(config: &ClockConfig, now: SimTime) -> Clock {
        let wall = match config.mode {
            ClockMode::Virtual => None,
            ClockMode::Wall => Some(Wall {
                real: Instant::now(),
                sim: now,
                speed: config.speed,
            }),
        };
        Clock { wall }
    }

    /// Wall mode: moves the world to the simulated time real time has reached. Nothing in
    /// virtual mode.
    pub(crate) fn catch_up(&self, world: &mut World) {
        let target = self.now(world);
        if target > world.now() {
            world
                .advance_to(target)
                .expect("the target is not in the past");
        }
    }

    /// The simulated time now, without moving the world: in wall mode the time real time
    /// has reached (what `catch_up` moves the world to), in virtual mode the world's.
    pub(crate) fn now(&self, world: &World) -> SimTime {
        let Some(wall) = &self.wall else {
            return world.now();
        };
        let elapsed = wall.real.elapsed().as_secs_f64() * wall.speed;
        // Never past the world's limit: the generator would run toward it forever.
        let target = wall
            .sim
            .plus(Duration::try_from_secs_f64(elapsed).unwrap_or(Duration::MAX))
            .min(world.time_limit());
        target.max(world.now())
    }

    /// Wall mode: real time maps to `t` from this instant on, after a step or a settle moved
    /// the world to `t`. Nothing in virtual mode.
    pub(crate) fn anchor(&mut self, t: SimTime) {
        if let Some(wall) = &mut self.wall {
            wall.real = Instant::now();
            wall.sim = t;
        }
    }
}
