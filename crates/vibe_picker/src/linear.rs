//! Dense linear algebra for the taste estimate: one symmetric positive-definite matrix of `DIMENSIONS` squared.

use crate::catalogue::DIMENSIONS as D;

/// A vector in double precision.
pub(crate) type Vector = [f64; D];

/// The lower-triangular `L` with `L Lᵀ = A`. Reads only the lower triangle of `a`, stored row by row.
pub(crate) fn cholesky(a: &[f64]) -> Vec<f64> {
    let mut lower = vec![0.0; D * D];
    for row in 0..D {
        for column in 0..=row {
            let mut sum = a[row * D + column];
            for k in 0..column {
                sum -= lower[row * D + k] * lower[column * D + k];
            }

            lower[row * D + column] = if row == column {
                sum.max(1e-300).sqrt()
            } else {
                sum / lower[column * D + column]
            };
        }
    }

    lower
}

/// `y` with `L y = b`.
pub(crate) fn solve_lower(lower: &[f64], b: &Vector) -> Vector {
    let mut y = [0.0; D];
    for row in 0..D {
        let sum = (0..row).fold(b[row], |sum, k| sum - lower[row * D + k] * y[k]);
        y[row] = sum / lower[row * D + row];
    }

    y
}

/// `x` with `Lᵀ x = y`.
pub(crate) fn solve_upper(lower: &[f64], y: &Vector) -> Vector {
    let mut x = [0.0; D];
    for row in (0..D).rev() {
        let sum = (row + 1..D).fold(y[row], |sum, k| sum - lower[k * D + row] * x[k]);
        x[row] = sum / lower[row * D + row];
    }

    x
}

/// `vector` scaled to length 1, or `None` when it is too short to have a direction.
pub(crate) fn direction(vector: &Vector) -> Option<Vector> {
    let length = vector.iter().map(|value| value * value).sum::<f64>().sqrt();
    if length <= 1e-9 {
        return None;
    }

    Some(vector.map(|value| value / length))
}
