// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Exact integer schematic coordinates (`mgu`, milli-grid units) and dihedral group `D4` transforms.
//!
//! Convention: `1` major grid step (`1G`) = `10,000 mgu` (= `10 pt` logical paper units),
//! and `1` standard sub-grid step = `1,000 mgu` (`0.1G`). All world coordinates remain exact
//! `i64` integers to guarantee zero floating-point drift across edits, routing, and serialization.

use serde::{Deserialize, Serialize};

use crate::error::{SchemError, SchemResult};

/// 1 standard schematic grid unit (`1G`) in milli-grid units (`10 pt` logical paper size).
pub const GRID_STEP_MGU: i64 = 10_000;

/// Fine sub-grid unit (`0.1G`) in milli-grid units.
pub const SUBGRID_MGU: i64 = 1_000;

/// Exact integer coordinate in milli-grid units (`mgu`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct CoordMgu(pub i64);

impl CoordMgu {
    pub const ZERO: Self = Self(0);

    /// Construct from major grid steps (`n * 10_000 mgu`) with overflow checking.
    pub fn from_grid(steps: i64) -> SchemResult<Self> {
        steps
            .checked_mul(GRID_STEP_MGU)
            .map(Self)
            .ok_or(SchemError::CoordOverflow {
                context: "CoordMgu::from_grid",
            })
    }

    /// Convert to floating-point grid units (`1.0 == 10_000 mgu`).
    #[must_use]
    pub fn to_grid_f64(self) -> f64 {
        self.0 as f64 / GRID_STEP_MGU as f64
    }

    /// Convert to logical typographic points (`10 pt == 1G == 10_000 mgu`, i.e., `1 pt == 1_000 mgu`).
    #[must_use]
    pub fn to_pt_f64(self) -> f64 {
        self.0 as f64 / SUBGRID_MGU as f64
    }

    /// Checked addition.
    pub fn checked_add(self, rhs: Self) -> SchemResult<Self> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(SchemError::CoordOverflow {
                context: "CoordMgu::checked_add",
            })
    }

    /// Checked subtraction.
    pub fn checked_sub(self, rhs: Self) -> SchemResult<Self> {
        self.0
            .checked_sub(rhs.0)
            .map(Self)
            .ok_or(SchemError::CoordOverflow {
                context: "CoordMgu::checked_sub",
            })
    }

    /// Snap to the nearest multiple of `step_mgu` (ties round away from zero).
    pub fn snap(self, step_mgu: i64) -> SchemResult<Self> {
        if step_mgu <= 0 {
            return Err(SchemError::InvalidOp(
                "grid snap step must be strictly positive".to_owned(),
            ));
        }
        // The rounding offset can exceed i64 even when the result fits.
        let step = i128::from(step_mgu);
        let value = i128::from(self.0);
        let shifted = value + value.signum() * (step / 2);
        i64::try_from((shifted / step) * step)
            .map(Self)
            .map_err(|_| SchemError::CoordOverflow {
                context: "CoordMgu::snap",
            })
    }
}

/// Exact 2D world point in `mgu` (right-handed Cartesian: `+x` right, `+y` up).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct PointI64 {
    pub x: i64,
    pub y: i64,
}

impl PointI64 {
    pub const ZERO: Self = Self { x: 0, y: 0 };

    #[must_use]
    pub const fn new(x: i64, y: i64) -> Self {
        Self { x, y }
    }

    /// Construct from major grid coordinates `(gx, gy)` (`1G = 10_000 mgu`).
    pub fn from_grid(gx: i64, gy: i64) -> SchemResult<Self> {
        Ok(Self {
            x: CoordMgu::from_grid(gx)?.0,
            y: CoordMgu::from_grid(gy)?.0,
        })
    }

    /// Checked vector addition.
    pub fn checked_add(self, rhs: Self) -> SchemResult<Self> {
        let x = self.x.checked_add(rhs.x).ok_or(SchemError::CoordOverflow {
            context: "PointI64::checked_add.x",
        })?;
        let y = self.y.checked_add(rhs.y).ok_or(SchemError::CoordOverflow {
            context: "PointI64::checked_add.y",
        })?;
        Ok(Self { x, y })
    }

    /// Checked vector subtraction.
    pub fn checked_sub(self, rhs: Self) -> SchemResult<Self> {
        let x = self.x.checked_sub(rhs.x).ok_or(SchemError::CoordOverflow {
            context: "PointI64::checked_sub.x",
        })?;
        let y = self.y.checked_sub(rhs.y).ok_or(SchemError::CoordOverflow {
            context: "PointI64::checked_sub.y",
        })?;
        Ok(Self { x, y })
    }

    /// Exact Manhattan distance in `u128` (overflow-free across full `i64` range).
    #[must_use]
    pub fn manhattan_dist(self, other: Self) -> u128 {
        self.x.abs_diff(other.x) as u128 + self.y.abs_diff(other.y) as u128
    }

    /// Snap both coordinates to `step_mgu`.
    pub fn snap(self, step_mgu: i64) -> SchemResult<Self> {
        Ok(Self {
            x: CoordMgu(self.x).snap(step_mgu)?.0,
            y: CoordMgu(self.y).snap(step_mgu)?.0,
        })
    }
}

/// Axis-aligned integer bounding box in `mgu`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct RectI64 {
    pub min_x: i64,
    pub min_y: i64,
    pub max_x: i64,
    pub max_y: i64,
}

impl RectI64 {
    /// Construct a normalized rectangle from two arbitrary corners.
    #[must_use]
    pub const fn from_corners(a: PointI64, b: PointI64) -> Self {
        let (min_x, max_x) = if a.x <= b.x { (a.x, b.x) } else { (b.x, a.x) };
        let (min_y, max_y) = if a.y <= b.y { (a.y, b.y) } else { (b.y, a.y) };
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// Construct a degenerate single-point bounding box.
    #[must_use]
    pub const fn from_point(p: PointI64) -> Self {
        Self {
            min_x: p.x,
            min_y: p.y,
            max_x: p.x,
            max_y: p.y,
        }
    }

    /// Return the tight bounding box enclosing both rectangles.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            min_x: if self.min_x < other.min_x {
                self.min_x
            } else {
                other.min_x
            },
            min_y: if self.min_y < other.min_y {
                self.min_y
            } else {
                other.min_y
            },
            max_x: if self.max_x > other.max_x {
                self.max_x
            } else {
                other.max_x
            },
            max_y: if self.max_y > other.max_y {
                self.max_y
            } else {
                other.max_y
            },
        }
    }

    /// Test inclusive containment of a point.
    #[must_use]
    pub const fn contains_point(self, p: PointI64) -> bool {
        p.x >= self.min_x && p.x <= self.max_x && p.y >= self.min_y && p.y <= self.max_y
    }

    /// Test closed-interval overlap between two rectangles.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    /// Expand on all four sides by `margin_mgu` (checked against overflow).
    pub fn expanded(self, margin_mgu: i64) -> SchemResult<Self> {
        let min_x = self
            .min_x
            .checked_sub(margin_mgu)
            .ok_or(SchemError::CoordOverflow {
                context: "RectI64::expanded.min_x",
            })?;
        let min_y = self
            .min_y
            .checked_sub(margin_mgu)
            .ok_or(SchemError::CoordOverflow {
                context: "RectI64::expanded.min_y",
            })?;
        let max_x = self
            .max_x
            .checked_add(margin_mgu)
            .ok_or(SchemError::CoordOverflow {
                context: "RectI64::expanded.max_x",
            })?;
        let max_y = self
            .max_y
            .checked_add(margin_mgu)
            .ok_or(SchemError::CoordOverflow {
                context: "RectI64::expanded.max_y",
            })?;
        Ok(Self::from_corners(
            PointI64::new(min_x, min_y),
            PointI64::new(max_x, max_y),
        ))
    }

    /// Width in `u128`.
    #[must_use]
    pub const fn width_u128(self) -> u128 {
        self.max_x.abs_diff(self.min_x) as u128
    }

    /// Height in `u128`.
    #[must_use]
    pub const fn height_u128(self) -> u128 {
        self.max_y.abs_diff(self.min_y) as u128
    }

    /// Integer midpoint, rounded toward the lower corner.
    #[must_use]
    pub const fn center(self) -> PointI64 {
        PointI64 {
            x: (self.min_x as i128 + self.max_x as i128).div_euclid(2) as i64,
            y: (self.min_y as i128 + self.max_y as i128).div_euclid(2) as i64,
        }
    }
}

/// The 8 orthogonal symmetries of the dihedral group `D4` (rotations & reflections).
///
/// Naming convention (column-vector application `M * [x, y]^T`):
/// - `R0`:    `( x,  y)` — identity
/// - `R90`:   `(-y,  x)` — 90° CCW
/// - `R180`:  `(-x, -y)` — 180°
/// - `R270`:  `( y, -x)` — 270° CCW (90° CW)
/// - `Mx`:    `( x, -y)` — mirror across X-axis (flip Y)
/// - `MxR90`: `( y,  x)` — `R90` applied after `Mx` (`R90 ∘ Mx`: flip Y, then rotate 90° CCW)
/// - `My`:    `(-x,  y)` — mirror across Y-axis (flip X) = `R180 ∘ Mx`
/// - `MyR90`: `(-y, -x)` — `R270 ∘ Mx`
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "UPPERCASE")]
pub enum TransformD4 {
    #[default]
    R0,
    R90,
    R180,
    R270,
    Mx,
    MxR90,
    My,
    MyR90,
}

impl TransformD4 {
    /// All 8 elements of `D4` in canonical order.
    pub const ALL: [Self; 8] = [
        Self::R0,
        Self::R90,
        Self::R180,
        Self::R270,
        Self::Mx,
        Self::MxR90,
        Self::My,
        Self::MyR90,
    ];

    /// 2×2 integer matrix `[[a, b], [c, d]]` where `(x', y') = (a*x + b*y, c*x + d*y)`.
    #[must_use]
    pub const fn matrix(self) -> [[i8; 2]; 2] {
        match self {
            Self::R0 => [[1, 0], [0, 1]],
            Self::R90 => [[0, -1], [1, 0]],
            Self::R180 => [[-1, 0], [0, -1]],
            Self::R270 => [[0, 1], [-1, 0]],
            Self::Mx => [[1, 0], [0, -1]],
            Self::MxR90 => [[0, 1], [1, 0]],
            Self::My => [[-1, 0], [0, 1]],
            Self::MyR90 => [[0, -1], [-1, 0]],
        }
    }

    /// Reconstruct `TransformD4` from a valid orthogonal signed permutation 2×2 matrix.
    #[must_use]
    pub const fn from_matrix(m: [[i8; 2]; 2]) -> Option<Self> {
        match m {
            [[1, 0], [0, 1]] => Some(Self::R0),
            [[0, -1], [1, 0]] => Some(Self::R90),
            [[-1, 0], [0, -1]] => Some(Self::R180),
            [[0, 1], [-1, 0]] => Some(Self::R270),
            [[1, 0], [0, -1]] => Some(Self::Mx),
            [[0, 1], [1, 0]] => Some(Self::MxR90),
            [[-1, 0], [0, 1]] => Some(Self::My),
            [[0, -1], [-1, 0]] => Some(Self::MyR90),
            _ => None,
        }
    }

    /// Group composition `self ∘ rhs` (applies `rhs` first, then `self`).
    #[must_use]
    pub const fn compose(self, rhs: Self) -> Self {
        let a = self.matrix();
        let b = rhs.matrix();
        let prod = [
            [
                a[0][0] * b[0][0] + a[0][1] * b[1][0],
                a[0][0] * b[0][1] + a[0][1] * b[1][1],
            ],
            [
                a[1][0] * b[0][0] + a[1][1] * b[1][0],
                a[1][0] * b[0][1] + a[1][1] * b[1][1],
            ],
        ];
        match Self::from_matrix(prod) {
            Some(t) => t,
            None => Self::R0,
        }
    }

    /// Group inverse `self^{-1}` (transpose of the orthogonal matrix).
    #[must_use]
    pub const fn inverse(self) -> Self {
        match self {
            Self::R0 => Self::R0,
            Self::R90 => Self::R270,
            Self::R180 => Self::R180,
            Self::R270 => Self::R90,
            Self::Mx => Self::Mx,
            Self::MxR90 => Self::MxR90,
            Self::My => Self::My,
            Self::MyR90 => Self::MyR90,
        }
    }

    /// Rotate an existing placement 90° CCW (`R90 ∘ self`).
    #[must_use]
    pub const fn rotate_ccw_90(self) -> Self {
        Self::R90.compose(self)
    }

    /// Mirror an existing placement across horizontal X-axis (`Mx ∘ self`).
    #[must_use]
    pub const fn mirror_x(self) -> Self {
        Self::Mx.compose(self)
    }

    /// Mirror an existing placement across vertical Y-axis (`My ∘ self`).
    #[must_use]
    pub const fn mirror_y(self) -> Self {
        Self::My.compose(self)
    }

    /// True if determinant is `-1` (improper rotation / mirror).
    #[must_use]
    pub const fn is_mirrored(self) -> bool {
        let m = self.matrix();
        (m[0][0] * m[1][1] - m[0][1] * m[1][0]) < 0
    }

    /// Apply linear `D4` transform to a local point (checked against `i64::MIN` negation overflow).
    pub fn apply_point(self, p: PointI64) -> SchemResult<PointI64> {
        let m = self.matrix();
        let x1 = (m[0][0] as i64)
            .checked_mul(p.x)
            .ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.x1",
            })?;
        let x2 = (m[0][1] as i64)
            .checked_mul(p.y)
            .ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.x2",
            })?;
        let y1 = (m[1][0] as i64)
            .checked_mul(p.x)
            .ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.y1",
            })?;
        let y2 = (m[1][1] as i64)
            .checked_mul(p.y)
            .ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.y2",
            })?;
        Ok(PointI64 {
            x: x1.checked_add(x2).ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.x",
            })?,
            y: y1.checked_add(y2).ok_or(SchemError::CoordOverflow {
                context: "TransformD4::apply_point.y",
            })?,
        })
    }

    /// Apply transform followed by translation `origin` (`self * p + origin`).
    pub fn apply_to_world(self, p: PointI64, origin: PointI64) -> SchemResult<PointI64> {
        self.apply_point(p)?.checked_add(origin)
    }

    /// Transform an axis-aligned local rectangle and translate by `origin`.
    pub fn apply_rect_to_world(self, rect: RectI64, origin: PointI64) -> SchemResult<RectI64> {
        let c0 = self.apply_to_world(PointI64::new(rect.min_x, rect.min_y), origin)?;
        let c1 = self.apply_to_world(PointI64::new(rect.max_x, rect.max_y), origin)?;
        Ok(RectI64::from_corners(c0, c1))
    }

    /// Text readability invariant: labels always render upright at `0°` horizontal baseline
    /// regardless of instance rotation or mirroring.
    #[must_use]
    pub const fn upright_text_angle_deg(self) -> i16 {
        let _ = self;
        0
    }
}
