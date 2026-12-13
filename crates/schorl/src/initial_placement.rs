use openxr::{Posef, ReferenceSpaceType, Space, SpaceLocation, SpaceLocationFlags, Time};
use schorl_panel::math::{Pose, Quat, Vec3};

use super::XrVulkanSession;

const WINDOW_DISTANCE_M: f32 = 2.0;
const WINDOW_GAP_M: f32 = 0.05;
const MIN_HORIZONTAL_LENGTH: f32 = 1e-4;

pub(super) enum InitialPlacement {
    Waiting(Option<Space>),
    Ready(HorizontalHead),
    Presented,
}

impl InitialPlacement {
    pub(super) fn sample(&mut self, xr: &XrVulkanSession, previous_display_time: Option<Time>) {
        let Self::Waiting(view_space) = self else {
            return;
        };
        let Some(display_time) = xr.last_display_time() else {
            return;
        };
        // A frame wait supplies a new prediction even when the runtime skips rendering.
        if Some(display_time) == previous_display_time {
            return;
        }
        let view = match view_space {
            Some(view) => view,
            None => {
                let Ok(view) = xr
                    .openxr_session()
                    .create_reference_space(ReferenceSpaceType::VIEW, Posef::IDENTITY)
                else {
                    return;
                };
                view_space.insert(view)
            }
        };
        if let Ok(location) = view.locate(xr.reference_space(), display_time)
            && let Some(head) = HorizontalHead::from_location(location)
        {
            *self = Self::Ready(head);
        }
    }
}

pub(super) struct HorizontalHead {
    position: Vec3,
    forward: Vec3,
    yaw: f32,
}

impl HorizontalHead {
    fn from_location(location: SpaceLocation) -> Option<Self> {
        let required = SpaceLocationFlags::POSITION_VALID | SpaceLocationFlags::ORIENTATION_VALID;
        if !location.location_flags.contains(required) {
            return None;
        }
        let position = location.pose.position;
        if ![position.x, position.y, position.z]
            .into_iter()
            .all(f32::is_finite)
        {
            return None;
        }
        let q = location.pose.orientation;
        let length = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
        if !length.is_finite() || length <= f32::EPSILON {
            return None;
        }
        let orientation = Quat::new(q.x / length, q.y / length, q.z / length, q.w / length);
        let forward = orientation.rotate(Vec3::new(0.0, 0.0, -1.0));
        let horizontal_length = forward.x.hypot(forward.z);
        if !horizontal_length.is_finite() || horizontal_length <= MIN_HORIZONTAL_LENGTH {
            return None;
        }
        let forward = Vec3::new(
            forward.x / horizontal_length,
            0.0,
            forward.z / horizontal_length,
        );
        Some(Self {
            position: Vec3::new(position.x, position.y, position.z),
            forward,
            yaw: (-forward.x).atan2(-forward.z),
        })
    }

    pub(super) fn window_poses(&self, widths: impl IntoIterator<Item = f32>) -> Vec<Pose> {
        let mut widths = widths.into_iter();
        let Some(first_width) = widths.next() else {
            return Vec::new();
        };
        let mut poses = vec![self.window_pose(0.0)];
        let mut right_edge = first_width * 0.5;
        let mut left_edge = right_edge;
        // On the shared front plane, disjoint horizontal extents stay disjoint in projection.
        for (index, width) in widths.enumerate() {
            let half_width = width * 0.5;
            let offset = if index % 2 == 0 {
                let center = right_edge + WINDOW_GAP_M + half_width;
                right_edge = center + half_width;
                center
            } else {
                let center = left_edge + WINDOW_GAP_M + half_width;
                left_edge = center + half_width;
                -center
            };
            poses.push(self.window_pose(offset));
        }
        poses
    }

    fn window_pose(&self, sideways: f32) -> Pose {
        let position = Vec3::new(
            self.position.x + self.forward.x * WINDOW_DISTANCE_M - self.forward.z * sideways,
            self.position.y,
            self.position.z + self.forward.z * WINDOW_DISTANCE_M + self.forward.x * sideways,
        );
        Pose::new(
            position,
            Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), self.yaw),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openxr::{Quaternionf, Vector3f};

    fn valid_flags() -> SpaceLocationFlags {
        SpaceLocationFlags::POSITION_VALID | SpaceLocationFlags::ORIENTATION_VALID
    }

    fn location(location_flags: SpaceLocationFlags, orientation: Quaternionf) -> SpaceLocation {
        SpaceLocation {
            location_flags,
            pose: Posef {
                position: Vector3f {
                    x: 3.0,
                    y: 1.6,
                    z: 4.0,
                },
                orientation,
            },
        }
    }

    #[test]
    fn requires_a_valid_position_and_horizontal_heading_in_the_same_sample() {
        for flag in [
            SpaceLocationFlags::ORIENTATION_VALID,
            SpaceLocationFlags::POSITION_VALID,
        ] {
            assert!(
                HorizontalHead::from_location(location(flag, Posef::IDENTITY.orientation))
                    .is_none()
            );
        }
        let half_sqrt = std::f32::consts::FRAC_1_SQRT_2;
        let looking_up = Quaternionf {
            x: half_sqrt,
            y: 0.0,
            z: 0.0,
            w: half_sqrt,
        };
        assert!(HorizontalHead::from_location(location(valid_flags(), looking_up)).is_none());
    }

    #[test]
    fn places_first_window_ahead_of_a_translated_and_turned_head() {
        let half_sqrt = std::f32::consts::FRAC_1_SQRT_2;
        let looking_left = Quaternionf {
            x: 0.0,
            y: half_sqrt,
            z: 0.0,
            w: half_sqrt,
        };
        let head = HorizontalHead::from_location(location(valid_flags(), looking_left)).unwrap();
        let first = &head.window_poses([1.2])[0];
        assert!((first.position.x - 1.0).abs() < 1e-5);
        assert!((first.position.y - 1.6).abs() < 1e-5);
        assert!((first.position.z - 4.0).abs() < 1e-5);
        let first_normal = first.orientation.rotate(Vec3::new(0.0, 0.0, 1.0));
        assert!((first_normal.x - 1.0).abs() < 1e-5);
    }

    #[test]
    fn startup_windows_are_in_front_with_disjoint_horizontal_projections() {
        let head =
            HorizontalHead::from_location(location(valid_flags(), Posef::IDENTITY.orientation))
                .unwrap();
        let widths = [1.2, 1.2, 0.8, 1.6];
        let poses = head.window_poses(widths);
        assert_eq!(poses.len(), widths.len());

        let projection = |index: usize| {
            let position = poses[index].position;
            let depth = head.position.z - position.z;
            assert!(depth > 0.0);
            assert!((depth - WINDOW_DISTANCE_M).abs() < 1e-5);
            let center = position.x - head.position.x;
            let half_width = widths[index] * 0.5;
            ((center - half_width) / depth, (center + half_width) / depth)
        };
        let (first_left, first_right) = projection(0);
        let (second_left, second_right) = projection(1);
        assert!(first_right < second_left);
        // The second window intersects a 90-degree horizontal frustum.
        assert!(second_left.max(-1.0) < second_right.min(1.0));
        assert!(projection(2).1 < first_left);
        assert!(second_right < projection(3).0);
    }
}
