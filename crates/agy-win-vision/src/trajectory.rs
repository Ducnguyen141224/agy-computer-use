use crate::types::PointF;
use std::f64::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TrajectorySample {
    pub position: PointF,
    pub velocity: PointF,
    pub accel: PointF,
}

/// Pure scalar Minimum-Jerk polynomial `s(t) = 10 t^3 - 15 t^4 + 6 t^5` for `t in [0, 1]`.
#[inline]
pub fn minimum_jerk_scalar(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * t * (10.0 + t * (-15.0 + 6.0 * t))
}

/// Computes Fitts's Law glide duration in milliseconds matching `PointerPresenter.MovePointer`.
#[inline]
pub fn compute_glide_duration_ms(
    distance_px: f64,
    target_size_px: f32,
    rendered_scale: f32,
    virtual_only: bool,
) -> f64 {
    let scale = (rendered_scale as f64).max(1.0);
    let d_eff = distance_px / scale;
    let w_eff = ((target_size_px as f64) / scale).clamp(16.0, 140.0);
    if virtual_only {
        (26.0 + 13.0 * (1.0 + d_eff / w_eff).log2()).clamp(28.0, 95.0)
    } else {
        (34.0 + 16.0 * (1.0 + d_eff / w_eff).log2()).clamp(38.0, 120.0)
    }
}

/// C2-continuous 6-DOF Quintic Hermite (Minimum-Jerk from rest) + C1-zero-endpoint lateral arc.
#[derive(Debug, Clone)]
pub struct MinimumJerkTrajectory {
    pub origin: PointF,
    pub target: PointF,
    pub initial_velocity: PointF,
    pub initial_accel: PointF,
    pub moved_at_ms: f64,
    pub duration_ms: f64,
    pub arc_bend: f64,
}

impl Default for MinimumJerkTrajectory {
    fn default() -> Self {
        Self::new(PointF::new(0.0, 0.0))
    }
}

impl MinimumJerkTrajectory {
    pub fn new(initial: PointF) -> Self {
        Self {
            origin: initial,
            target: initial,
            initial_velocity: PointF::default(),
            initial_accel: PointF::default(),
            moved_at_ms: 0.0,
            duration_ms: 0.0,
            arc_bend: 1.0,
        }
    }

    pub fn snap_to(&mut self, point: PointF, now_ms: f64) {
        self.origin = point;
        self.target = point;
        self.initial_velocity = PointF::default();
        self.initial_accel = PointF::default();
        self.moved_at_ms = now_ms;
        self.duration_ms = 0.0;
    }

    #[inline]
    pub fn is_in_flight(&self, now_ms: f64) -> bool {
        self.duration_ms > 0.0 && (now_ms - self.moved_at_ms) < self.duration_ms
    }

    /// Wait duration until the pointer reaches ~94.2% of the minimum-jerk path (`t = 0.80`),
    /// allowing input dispatch while the smooth deceleration tail finishes concurrently.
    #[inline]
    pub fn close_enough_wait_ms(&self) -> u32 {
        if self.duration_ms <= 0.0 {
            0
        } else {
            (self.duration_ms * 0.80).ceil() as u32
        }
    }

    /// Retargets smoothly from current state at `now_ms`, preserving clamped C2 velocity/acceleration
    /// if already in flight. Returns integer ceiling glide duration in milliseconds.
    pub fn retarget(
        &mut self,
        point: PointF,
        now_ms: f64,
        immediate: bool,
        target_size: f32,
        rendered_scale: f32,
        virtual_only: bool,
    ) -> u32 {
        let current = self.sample(now_ms);
        let dx = (point.x - current.position.x) as f64;
        let dy = (point.y - current.position.y) as f64;
        let distance = (dx * dx + dy * dy).sqrt();

        if immediate || distance <= 1.5 {
            self.snap_to(point, now_ms);
            return 0;
        }

        self.origin = current.position;
        self.target = point;
        let duration =
            compute_glide_duration_ms(distance, target_size, rendered_scale, virtual_only);
        self.duration_ms = duration;
        self.arc_bend = -self.arc_bend;

        let vel = current.velocity;
        let speed = ((vel.x as f64) * (vel.x as f64) + (vel.y as f64) * (vel.y as f64)).sqrt();
        let max_speed = distance * 2.0 / duration;
        if speed <= 1e-4 {
            self.initial_velocity = PointF::default();
            self.initial_accel = PointF::default();
        } else {
            let v_clamp = (max_speed / speed).min(1.0);
            let dot = ((vel.x as f64) * dx + (vel.y as f64) * dy) / (speed * distance.max(1.0));
            let v_damp = if dot < 0.0 { v_clamp * 0.3 } else { v_clamp };
            self.initial_velocity = PointF::new(
                ((vel.x as f64) * v_damp) as f32,
                ((vel.y as f64) * v_damp) as f32,
            );

            let acc = current.accel;
            let acc_mag =
                ((acc.x as f64) * (acc.x as f64) + (acc.y as f64) * (acc.y as f64)).sqrt();
            let max_acc = distance * 8.0 / (duration * duration);
            let a_clamp = if acc_mag > 1e-6 {
                (max_acc / acc_mag).min(1.0) * if dot < 0.0 { 0.2 } else { 1.0 }
            } else {
                0.0
            };
            self.initial_accel = PointF::new(
                ((acc.x as f64) * a_clamp) as f32,
                ((acc.y as f64) * a_clamp) as f32,
            );
        }

        self.moved_at_ms = now_ms;
        duration.ceil() as u32
    }

    pub fn sample(&self, now_ms: f64) -> TrajectorySample {
        let cap_t = self.duration_ms;
        let t = if cap_t <= 0.0 {
            1.0
        } else {
            ((now_ms - self.moved_at_ms) / cap_t).clamp(0.0, 1.0)
        };
        if t >= 1.0 {
            return TrajectorySample {
                position: self.target,
                velocity: PointF::default(),
                accel: PointF::default(),
            };
        }

        let dx = (self.target.x - self.origin.x) as f64;
        let dy = (self.target.y - self.origin.y) as f64;
        let u0x = (self.initial_velocity.x as f64) * cap_t;
        let u0y = (self.initial_velocity.y as f64) * cap_t;
        let w0x = (self.initial_accel.x as f64) * cap_t * cap_t;
        let w0y = (self.initial_accel.y as f64) * cap_t * cap_t;

        let c3x = 10.0 * dx - 6.0 * u0x - 1.5 * w0x;
        let c4x = -15.0 * dx + 8.0 * u0x + 1.5 * w0x;
        let c5x = 6.0 * dx - 3.0 * u0x - 0.5 * w0x;

        let c3y = 10.0 * dy - 6.0 * u0y - 1.5 * w0y;
        let c4y = -15.0 * dy + 8.0 * u0y + 1.5 * w0y;
        let c5y = 6.0 * dy - 3.0 * u0y - 0.5 * w0y;

        let mut px =
            (self.origin.x as f64) + t * (u0x + t * (0.5 * w0x + t * (c3x + t * (c4x + t * c5x))));
        let mut py =
            (self.origin.y as f64) + t * (u0y + t * (0.5 * w0y + t * (c3y + t * (c4y + t * c5y))));

        let mut vx = (u0x + t * (w0x + t * (3.0 * c3x + t * (4.0 * c4x + 5.0 * t * c5x)))) / cap_t;
        let mut vy = (u0y + t * (w0y + t * (3.0 * c3y + t * (4.0 * c4y + 5.0 * t * c5y)))) / cap_t;

        let inv_t2 = 1.0 / (cap_t * cap_t);
        let mut ax = (w0x + t * (6.0 * c3x + t * (12.0 * c4x + 20.0 * t * c5x))) * inv_t2;
        let mut ay = (w0y + t * (6.0 * c3y + t * (12.0 * c4y + 20.0 * t * c5y))) * inv_t2;

        let dist = (dx * dx + dy * dy).sqrt();
        if dist > 24.0 {
            let nx = -dy / dist;
            let ny = dx / dist;
            let amp = (dist * 0.042).min(16.0) * self.arc_bend;
            let omt = 1.0 - t;
            let bow = 16.0 * t * t * omt * omt * amp;
            let dbow = 32.0 * t * omt * (1.0 - 2.0 * t) * amp / cap_t;
            let ddbow = 32.0 * (1.0 - 6.0 * t + 6.0 * t * t) * amp * inv_t2;
            px += nx * bow;
            py += ny * bow;
            vx += nx * dbow;
            vy += ny * dbow;
            ax += nx * ddbow;
            ay += ny * ddbow;
        }

        TrajectorySample {
            position: PointF::new(px as f32, py as f32),
            velocity: PointF::new(vx as f32, vy as f32),
            accel: PointF::new(ax as f32, ay as f32),
        }
    }
}

/// Custom multi-agent `CursorOverlay` profile trajectory matching the strict protocol specification.
#[derive(Debug, Clone)]
pub struct CustomCursorMotion {
    pub from: PointF,
    pub target: PointF,
    pub moved_at_ms: f64,
    pub duration_ms: f64,
    pub moves: u32,
    pub phase: f64,
    pub bend: f64,
}

impl Default for CustomCursorMotion {
    fn default() -> Self {
        Self {
            from: PointF::default(),
            target: PointF::default(),
            moved_at_ms: 0.0,
            duration_ms: 0.0,
            moves: 0,
            phase: 0.0,
            bend: 1.0,
        }
    }
}

impl CustomCursorMotion {
    #[expect(
        clippy::too_many_arguments,
        reason = "Preserves explicit multi-parameter Win32 action signature"
    )]
    pub fn move_to(
        &mut self,
        target: PointF,
        now_ms: f64,
        travel_ms: i32,
        travel_range: Option<(i32, i32)>,
        motion_seed: i32,
        bow: f64,
        overshoot: f64,
        tremor: f64,
    ) {
        self.from = self.position(now_ms, bow, overshoot, tremor);
        self.target = target;
        self.moved_at_ms = now_ms;
        let dx = (target.x - self.from.x) as f64;
        let dy = (target.y - self.from.y) as f64;
        let dist = (dx * dx + dy * dy).sqrt();
        self.duration_ms = if let Some((min_ms, max_ms)) = travel_range {
            (min_ms as f64 + (max_ms - min_ms) as f64 * (dist / 1200.0).min(1.0)).round()
        } else {
            travel_ms.max(0) as f64
        };
        self.moves = self.moves.wrapping_add(1);
        // Deterministic xorshift-mixed pseudo-random phase & bend seeded by `motion_seed ^ moves`.
        let mut seed = ((motion_seed as u32).wrapping_mul(397)) ^ self.moves ^ 0x9E37_79B9;
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        self.phase = ((seed & 0xFFFF) as f64 / 65535.0) * PI * 2.0;
        self.bend = if (seed & 0x1_0000) == 0 { -1.0 } else { 1.0 };
    }

    pub fn position(&self, now_ms: f64, bow: f64, overshoot: f64, tremor: f64) -> PointF {
        let t = if self.duration_ms <= 0.0 {
            1.0
        } else {
            ((now_ms - self.moved_at_ms) / self.duration_ms).clamp(0.0, 1.0)
        };
        if t >= 1.0 {
            return self.target;
        }
        let smooth = |v: f64| v * v * (3.0 - 2.0 * v);
        let eased = if overshoot == 0.0 {
            smooth(t)
        } else if t <= 0.8 {
            smooth(t / 0.8) * (1.0 + overshoot)
        } else {
            1.0 + overshoot * (1.0 - smooth((t - 0.8) / 0.2))
        };
        let dx = (self.target.x - self.from.x) as f64;
        let dy = (self.target.y - self.from.y) as f64;
        let distance = (dx * dx + dy * dy).sqrt();
        let curve = (PI * t).sin() * (distance * 0.12).min(80.0) * bow * self.bend;
        let noise = tremor * (PI * t).sin() * (t * 20.0 + self.phase).sin();
        let (nx, ny) = if distance == 0.0 {
            (0.0, 0.0)
        } else {
            (-dy / distance, dx / distance)
        };
        PointF::new(
            (self.from.x as f64 + dx * eased + nx * curve + noise) as f32,
            (self.from.y as f64 + dy * eased + ny * curve + noise) as f32,
        )
    }
}
