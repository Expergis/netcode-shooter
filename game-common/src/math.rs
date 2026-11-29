//! 2D Math helpers

use glam::Vec2;

/// Linearly interpolates between scalar `a` and `b` by factor `t`.
#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    return  a + (b - a) * t
}

/// Linearly interpolates between `Vec2` `a` and `b` by factor `t`.
#[inline]
pub fn lerp_vec2(a: Vec2, b: Vec2, t: f32) -> Vec2 {
    return  a + (b - a) * t
}

/// Tests whether line segment `(p, p + d)` intersects circle at `centre` with `radius`.
/// Returns parametric distance `t ∈ [0, 1]` of first intersection if hit.
pub fn segment_circle_intersect(
        p: Vec2,
        d: Vec2,
        centre: Vec2,
        radius: f32,
    ) -> Option<f32> {
        let a = d.dot(d);
        if a < 1e-6 {
            return None;
        }

        let m = p - centre;
        let c = m.dot(m) - radius * radius;

        // Origin is inside or on the circle: instant hit at the muzzle!
        if c <= 0.0 {
            return Some(0.0);
        }

        let b = m.dot(d);

        // Ray starts outside and points away from the circle
        if b > 0.0 {
            return None;
        }

        let discriminant = b * b - a * c;
        if discriminant < 0.0 {
            return None;
        }

        let t = (-b - discriminant.sqrt()) / a;
        if (0.0..=1.0).contains(&t) {
            Some(t)
        } else {
            None
        }
    }

#[inline]
pub fn segment_hits_circle(p: Vec2, d: Vec2, centre: Vec2, radius: f32) -> bool {
    segment_circle_intersect(p, d, centre, radius).is_some()
}
