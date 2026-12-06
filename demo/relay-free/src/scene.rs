use std::f32::consts::TAU;
use std::ops::{Add, Mul, Sub};

pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 180;
const WALK_SPEED: f32 = 3.0;
const LOOK_SPEED: f32 = 1.5;
const FAR: f32 = 48.0;
const NEAR: f32 = 0.001;
const SKY: Vec3 = Vec3(43.0, 61.0, 83.0);
const LIGHT: Vec3 = Vec3(-0.48, 0.8, -0.36);
const CUBE_SIN: f32 = 0.42261827;
const CUBE_COS: f32 = 0.9063078;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Vec3(f32, f32, f32);

impl Vec3 {
	fn dot(self, other: Self) -> f32 {
		self.0 * other.0 + self.1 * other.1 + self.2 * other.2
	}

	fn rotate_y(self, sin: f32, cos: f32) -> Self {
		Self(cos * self.0 + sin * self.2, self.1, cos * self.2 - sin * self.0)
	}
}

impl Add for Vec3 {
	type Output = Self;

	fn add(self, other: Self) -> Self {
		Self(self.0 + other.0, self.1 + other.1, self.2 + other.2)
	}
}

impl Sub for Vec3 {
	type Output = Self;

	fn sub(self, other: Self) -> Self {
		Self(self.0 - other.0, self.1 - other.1, self.2 - other.2)
	}
}

impl Mul<f32> for Vec3 {
	type Output = Self;

	fn mul(self, scale: f32) -> Self {
		Self(self.0 * scale, self.1 * scale, self.2 * scale)
	}
}

#[derive(Clone, Copy, PartialEq)]
pub struct Camera {
	position: Vec3,
	yaw: f32,
	pitch: f32,
}

impl Default for Camera {
	fn default() -> Self {
		Self {
			position: Vec3(0.0, 1.65, 0.0),
			yaw: 0.0,
			pitch: -0.12,
		}
	}
}

impl Camera {
	pub fn turn(&mut self, yaw: f32, pitch: f32, seconds: f32) {
		self.yaw = (self.yaw + yaw * LOOK_SPEED * seconds).rem_euclid(TAU);
		self.pitch = (self.pitch + pitch * LOOK_SPEED * seconds).clamp(-1.52, 1.52);
	}

	pub fn walk(&mut self, strafe: f32, forward: f32, seconds: f32) {
		let (sin, cos) = self.yaw.sin_cos();
		let right = Vec3(cos, 0.0, -sin);
		let ahead = Vec3(sin, 0.0, cos);
		let scale = WALK_SPEED * seconds / strafe.hypot(forward).max(1.0);
		self.position = self.position + (right * strafe + ahead * forward) * scale;
	}

	pub fn render(&self, pixels: &mut [u32]) {
		let (sy, cy) = self.yaw.sin_cos();
		let (sp, cp) = self.pitch.sin_cos();
		let forward = Vec3(sy * cp, sp, cy * cp);
		let right = Vec3(cy, 0.0, -sy);
		let up = Vec3(-sy * sp, cp, -cy * sp);
		// One vertical screen unit spans half the frame. This gives a 59° vertical FOV.
		let pixel_size = 2.0 * 0.56 / HEIGHT as f32;

		for (y, row) in pixels.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
			let row_ray = forward + up * ((HEIGHT as f32 * 0.5 - y as f32 - 0.5) * pixel_size);
			for (x, pixel) in row.iter_mut().enumerate() {
				let ray = row_ray + right * ((x as f32 + 0.5 - WIDTH as f32 * 0.5) * pixel_size);
				*pixel = trace(self.position, ray);
			}
		}
	}
}

fn trace(origin: Vec3, ray: Vec3) -> u32 {
	let ground_distance = -origin.1 / ray.1;
	let on_ground = ray.1 < 0.0 && ground_distance < FAR;
	let mut distance = if on_ground { ground_distance } else { FAR };
	let mut color = if on_ground {
		ground(origin + ray * ground_distance, ground_distance)
	} else {
		SKY
	};

	let objects = [
		sphere(origin - Vec3(-2.25, 0.92, 6.5), ray, 0.92).map(|hit| (hit, Vec3(238.0, 112.0, 91.0))),
		cube(
			(origin - Vec3(0.0, 0.76, 6.6)).rotate_y(-CUBE_SIN, CUBE_COS),
			ray.rotate_y(-CUBE_SIN, CUBE_COS),
			0.76,
		)
		.map(|(depth, normal)| ((depth, normal.rotate_y(CUBE_SIN, CUBE_COS)), Vec3(88.0, 183.0, 246.0))),
		cone(origin - Vec3(2.25, 1.95, 6.5), ray, 0.92, 1.95).map(|hit| (hit, Vec3(102.0, 224.0, 164.0))),
	];
	for ((depth, normal), albedo) in objects.into_iter().flatten() {
		if depth < distance {
			let diffuse = (normal.dot(LIGHT) / normal.dot(normal).max(1e-8).sqrt()).max(0.0);
			color = albedo * (0.35 + 0.65 * diffuse);
			distance = depth;
		}
	}

	let fog = (distance / FAR).powi(2);
	let Vec3(red, green, blue) = color * (1.0 - fog) + SKY * fog;
	(red as u32) << 16 | (green as u32) << 8 | blue as u32
}

fn ground(point: Vec3, distance: f32) -> Vec3 {
	let x = (point.0 - point.0.round()).abs();
	let z = (point.2 - point.2.round()).abs();
	let line = (1.0 - x.min(z) / (0.018 + distance * 0.002)).max(0.0);
	Vec3(21.0, 33.0, 43.0) + Vec3(39.0, 63.0, 69.0) * line
}

type Hit = (f32, Vec3);

// Solves a*t² + 2*b*t + c. A cone ray can be parallel to its side, reducing this to a line.
fn roots(a: f32, b: f32, c: f32) -> [f32; 2] {
	if a.abs() < 1e-7 {
		return [-0.5 * c / b, f32::INFINITY];
	}
	let discriminant = b * b - a * c;
	if discriminant < 0.0 {
		return [f32::INFINITY; 2];
	}
	let delta = discriminant.sqrt().copysign(a);
	[(-b - delta) / a, (-b + delta) / a]
}

fn sphere(origin: Vec3, ray: Vec3, radius: f32) -> Option<Hit> {
	let depth = roots(ray.dot(ray), origin.dot(ray), origin.dot(origin) - radius * radius)
		.into_iter()
		.find(|&depth| (NEAR..FAR).contains(&depth))?;
	Some((depth, origin + ray * depth))
}

fn cube(origin: Vec3, ray: Vec3, half: f32) -> Option<Hit> {
	let axes = [
		(origin.0, ray.0, Vec3(1.0, 0.0, 0.0)),
		(origin.1, ray.1, Vec3(0.0, 1.0, 0.0)),
		(origin.2, ray.2, Vec3(0.0, 0.0, 1.0)),
	];
	let mut entry = (f32::NEG_INFINITY, Vec3(0.0, 0.0, 0.0));
	let mut exit = (f32::INFINITY, entry.1);
	for (position, direction, normal) in axes {
		if direction.abs() < 1e-7 {
			if position.abs() > half {
				return None;
			}
			continue;
		}
		let near = (-half * direction.signum() - position) / direction;
		let far = (half * direction.signum() - position) / direction;
		if near > entry.0 {
			entry = (near, normal * -direction.signum());
		}
		if far < exit.0 {
			exit = (far, normal * direction.signum());
		}
	}
	let hit = if entry.0 >= NEAR { entry } else { exit };
	(entry.0 <= exit.0 && (NEAR..FAR).contains(&hit.0)).then_some(hit)
}

fn cone(origin: Vec3, ray: Vec3, radius: f32, height: f32) -> Option<Hit> {
	let slope = (radius / height).powi(2);
	let a = ray.0 * ray.0 + ray.2 * ray.2 - slope * ray.1 * ray.1;
	let b = origin.0 * ray.0 + origin.2 * ray.2 - slope * origin.1 * ray.1;
	let c = origin.0 * origin.0 + origin.2 * origin.2 - slope * origin.1 * origin.1;
	let side = roots(a, b, c).into_iter().find_map(|depth| {
		if !(NEAR..FAR).contains(&depth) {
			return None;
		}
		let point = origin + ray * depth;
		(-height..=0.0)
			.contains(&point.1)
			.then_some((depth, Vec3(point.0, -slope * point.1, point.2)))
	});
	let cap_depth = (-height - origin.1) / ray.1;
	if (NEAR..side.map_or(FAR, |hit| hit.0)).contains(&cap_depth) {
		let point = origin + ray * cap_depth;
		if point.0 * point.0 + point.2 * point.2 <= radius * radius {
			return Some((cap_depth, Vec3(0.0, -1.0, 0.0)));
		}
	}
	side
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::f32::consts::FRAC_PI_2;

	#[test]
	fn turning_leaves_position_fixed_and_walking_follows_yaw() {
		let mut camera = Camera::default();
		let start = camera.position;
		camera.turn(1.0, 2.0, FRAC_PI_2 / LOOK_SPEED);
		assert_eq!(camera.position, start);
		assert_eq!(camera.pitch, 1.52);
		camera.walk(0.0, 1.0, 1.0);
		assert!((camera.position.0 - WALK_SPEED).abs() < 1e-5);
		assert_eq!(camera.position.1, start.1);
		assert!(camera.position.2.abs() < 1e-5);
	}

	#[test]
	fn diagonal_walking_preserves_speed() {
		let mut camera = Camera::default();
		camera.walk(-1.0, 1.0, 0.5);
		assert!(camera.position.0 < 0.0 && camera.position.2 > 0.0);
		assert!((camera.position.0.hypot(camera.position.2) - WALK_SPEED / 2.0).abs() < 1e-6);
	}

	#[test]
	fn intersections_include_cube_exit_and_cone_base() {
		let ahead = Vec3(0.0, 0.0, 1.0);
		assert_eq!(sphere(Vec3(0.0, 0.0, -4.0), ahead, 1.0).unwrap().0, 3.0);
		assert_eq!(cube(Vec3(0.0, 0.0, 0.0), ahead, 1.0), Some((1.0, ahead)));
		let up = Vec3(0.0, 1.0, 0.0);
		assert_eq!(cone(Vec3(0.0, -3.0, 0.0), up, 1.0, 2.0), Some((1.0, up * -1.0)));
	}

	#[test]
	fn default_frame_contains_all_three_objects() {
		let mut pixels = vec![0; WIDTH * HEIGHT];
		Camera::default().render(&mut pixels);
		let row = &pixels[HEIGHT / 2 * WIDTH..][..WIDTH];
		assert!(row[..WIDTH / 3].iter().any(|pixel| (pixel >> 16) > 120));
		assert!(row[WIDTH / 3..2 * WIDTH / 3].iter().any(|pixel| (pixel & 255) > 155));
		assert!(
			row[2 * WIDTH / 3..]
				.iter()
				.any(|pixel| ((pixel >> 8) & 255) > (pixel & 255) + 30)
		);
	}
}
