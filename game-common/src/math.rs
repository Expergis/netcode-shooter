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

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) {
        assert!(
            (a - b).abs() <= 1e-5,
            "expected {a} to approximately equal {b}"
        );
    }

    #[test]
    fn lerp_interpolates_scalar() {
        approx(lerp(10.0, 20.0, 0.0), 10.0);
        approx(lerp(10.0, 20.0, 0.5), 15.0);
        approx(lerp(10.0, 20.0, 1.0), 20.0);
        approx(lerp(10.0, 20.0, 0.25), 12.5);
    }

    #[test]
    fn lerp_vec2_interpolates_components() {
        let a = Vec2::new(0.0, 10.0);
        let b = Vec2::new(10.0, 20.0);

        let p0 = lerp_vec2(a, b, 0.0);
        approx(p0.x, a.x);
        approx(p0.y, a.y);

        let p_half = lerp_vec2(a, b, 0.5);
        approx(p_half.x, 5.0);
        approx(p_half.y, 15.0);

        let p1 = lerp_vec2(a, b, 1.0);
        approx(p1.x, b.x);
        approx(p1.y, b.y);
    }

    #[test]
    fn segment_circle_direct_hit_returns_first_intersection() {
        // Segment from x = -2 to x = 2, circle at origin radius 0.5.
        // First hit is at x = -0.5, which is 1.5 / 4.0 of the segment.
        let t = segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .expect("ray should hit");
        approx(t, 0.375);
    }

    #[test]
    fn segment_circle_tangent_hit() {
        let t = segment_circle_intersect(
            Vec2::new(-2.0, 0.5),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .expect("tangent ray should hit");
        approx(t, 0.5);
    }

    #[test]
    fn segment_circle_near_miss_returns_none() {
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.6),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_circle_pointing_away_returns_none() {
        assert!(segment_circle_intersect(
            Vec2::new(2.0, 0.0),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_circle_short_segment_returns_none() {
        // Segment ends at x = -1, circle starts at x = -0.5.
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::new(1.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_circle_center_beyond_segment_end_returns_none() {
        // Circle is at x = 3 but segment ends at x = 2.
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::new(4.0, 0.0),
            Vec2::new(3.0, 0.0),
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_circle_origin_inside_returns_zero() {
        let t = segment_circle_intersect(
            Vec2::ZERO,
            Vec2::new(1.0, 0.0),
            Vec2::new(0.1, 0.0),
            0.5,
        )
        .expect("origin inside circle should hit");
        approx(t, 0.0);
    }

    #[test]
    fn segment_circle_origin_on_boundary_returns_zero() {
        let t = segment_circle_intersect(
            Vec2::new(-0.5, 0.0),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .expect("origin on boundary should hit");
        approx(t, 0.0);
    }

    #[test]
    fn segment_circle_zero_length_ray_returns_none() {
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::ZERO,
            Vec2::ZERO,
            0.5,
        )
        .is_none());

        // Lengths with squared length below the epsilon threshold are rejected.
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::new(1e-4, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_circle_direction_length_is_max_range() {
        // Unit-length segment from x = -2 to x = -1 cannot reach the circle.
        assert!(segment_circle_intersect(
            Vec2::new(-2.0, 0.0),
            Vec2::new(1.0, 0.0),
            Vec2::ZERO,
            0.5,
        )
        .is_none());
    }

    #[test]
    fn segment_hits_circle_wrapper_matches_intersection() {
        assert!(segment_hits_circle(
            Vec2::new(-2.0, 0.0),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        ));
        assert!(!segment_hits_circle(
            Vec2::new(-2.0, 2.0),
            Vec2::new(4.0, 0.0),
            Vec2::ZERO,
            0.5,
        ));
    }
}
