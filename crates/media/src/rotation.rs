//! Reading the display rotation from a stream's side data.

use frame::Rotation;

/// A display matrix is nine native-endian `int32` cells: a 3x3 transform in
/// 16.16 fixed point. Only the direction of the first column is needed to pick
/// a quarter turn, so the magnitude is ignored.
///
/// The mapping is `av_display_rotation_set` inverted: a matrix written for 90°
/// clockwise has `matrix[1]` positive and `matrix[0]` zero, and the frame must
/// be turned 90° clockwise to display upright.
pub(crate) fn from_display_matrix(data: &[u8]) -> Option<Rotation> {
    let (chunks, _) = data.as_chunks::<4>();
    let cells: Vec<i32> = chunks.iter().take(9).map(|chunk| i32::from_ne_bytes(*chunk)).collect();
    let matrix: [i32; 9] = cells.try_into().ok()?;
    Some(from_cells(&matrix))
}

/// The older `rotate` metadata tag, in whole degrees.
pub(crate) fn from_tag(value: &str) -> Option<Rotation> {
    let degrees = value.trim().parse::<i32>().ok()?;
    Some(Rotation::from_degrees(degrees))
}

fn from_cells(matrix: &[i32; 9]) -> Rotation {
    let x = i64::from(matrix[0]).abs();
    let y = i64::from(matrix[1]).abs();
    if x == 0 && y == 0 {
        return Rotation::None;
    }
    if x >= y {
        if matrix[0] >= 0 {
            Rotation::None
        } else {
            Rotation::Clockwise180
        }
    } else if matrix[1] >= 0 {
        Rotation::Clockwise90
    } else {
        Rotation::Clockwise270
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These are the matrices `av_display_rotation_set(matrix, degrees)` writes,
    // with 1.0 as 1 << 16.
    const IDENTITY: [i32; 9] = [65536, 0, 0, 0, 65536, 0, 0, 0, 65536];
    const QUARTER: [i32; 9] = [0, 65536, 0, -65536, 0, 0, 0, 0, 65536];
    const HALF: [i32; 9] = [-65536, 0, 0, 0, -65536, 0, 0, 0, 65536];
    const THREE_QUARTERS: [i32; 9] = [0, -65536, 0, 65536, 0, 0, 0, 0, 65536];

    fn bytes(matrix: [i32; 9]) -> Vec<u8> {
        matrix.into_iter().flat_map(i32::to_ne_bytes).collect::<Vec<_>>()
    }

    #[test]
    fn the_four_canonical_matrices_map_to_quarter_turns() {
        assert_eq!(from_cells(&IDENTITY), Rotation::None);
        assert_eq!(from_cells(&QUARTER), Rotation::Clockwise90);
        assert_eq!(from_cells(&HALF), Rotation::Clockwise180);
        assert_eq!(from_cells(&THREE_QUARTERS), Rotation::Clockwise270);
    }

    #[test]
    fn a_truncated_matrix_is_ignored() {
        assert_eq!(from_display_matrix(&bytes(IDENTITY)[..35]), None);
    }

    #[test]
    fn a_side_data_buffer_decodes_from_native_bytes() {
        assert_eq!(from_display_matrix(&bytes(QUARTER)), Some(Rotation::Clockwise90));
    }

    #[test]
    fn a_degenerate_matrix_is_not_a_rotation() {
        assert_eq!(from_cells(&[0; 9]), Rotation::None);
    }

    #[test]
    fn the_rotate_tag_rounds_to_a_quarter_turn() {
        assert_eq!(from_tag("90"), Some(Rotation::Clockwise90));
        assert_eq!(from_tag("-90"), Some(Rotation::Clockwise270));
        assert_eq!(from_tag("180"), Some(Rotation::Clockwise180));
        assert_eq!(from_tag(" 0 "), Some(Rotation::None));
        assert_eq!(from_tag("sideways"), None);
    }
}
