//! The column order of the Float and Double columns of a written GeoParquet footer.
//!
//! The `parquet` crate declares these columns with the `IEEE_754_TOTAL_ORDER` column order, and
//! offers no option to choose another. Arrow C++ (GDAL 3.13.3, pyarrow) does not know that order
//! and drops the min/max statistics of such columns, so it could not skip row groups by the
//! covering bounding-box columns. The crate leaves NaN out of the bounds of a chunk that has other
//! values, and orders -0.0 below +0.0 in its bounds (a chunk of both signs has -0.0 as its minimum and
//! +0.0 as its maximum, which is the `TYPE_DEFINED_ORDER` convention), so the footer is rewritten to declare that order, in place: both orders encode to
//! three bytes of the footer. A chunk of only NaN keeps NaN bounds, and no comparison matches its
//! rows (checked with pyarrow dataset filters and GDAL spatial filters on such files).

use std::io::{self, Write};

/// The footer's end: `column_orders` is its last field, then the struct stop byte, the footer
/// length and `PAR1`.
const END: usize = 1 + 4 + 4;
/// One `ColumnOrder` union of Thrift compact: field 1 (`TYPE_DEFINED_ORDER`) or 2
/// (`IEEE_754_TOTAL_ORDER`), an empty struct, and the union's stop byte.
const TYPE_DEFINED: [u8; 3] = [0x1c, 0, 0];
const IEEE_754_TOTAL_ORDER: [u8; 3] = [0x2c, 0, 0];

/// A writer of a Parquet file that declares the `TYPE_DEFINED_ORDER` for its Float and Double
/// columns. It holds back the footer's tail until `finish`.
pub(super) struct ColumnOrderWriter<W: Write> {
    inner: W,
    held: Vec<u8>,
    columns: usize,
}

impl<W: Write> ColumnOrderWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self { inner, held: Vec::new(), columns: 0 }
    }

    /// The number of leaf columns of the file, known before its footer is written.
    pub(super) fn set_columns(&mut self, columns: usize) {
        self.columns = columns;
    }

    /// The most bytes the footer's column orders and its end take: a list header of at most six
    /// bytes, then three bytes a column.
    fn tail(&self) -> usize {
        6 + 3 * self.columns + END
    }

    /// Rewrites the column orders, writes the held bytes and returns the output.
    pub(super) fn finish(mut self) -> io::Result<W> {
        let declared = declare_type_defined_order(&mut self.held, self.columns);
        // A `parquet` update that lays the footer out differently would leave the statistics
        // unreadable by Arrow C++ without a word: tests fail instead.
        debug_assert!(declared, "the footer's column orders were not found at its end");
        self.inner.write_all(&self.held)?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for ColumnOrderWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Only the last `tail` bytes written are kept: the rest goes to the output as it comes.
        let tail = self.tail();
        let free = (self.held.len() + buf.len()).saturating_sub(tail);
        let from_held = free.min(self.held.len());
        self.inner.write_all(&self.held[..from_held])?;
        self.held.drain(..from_held);
        let from_buf = free - from_held;
        self.inner.write_all(&buf[..from_buf])?;
        self.held.extend_from_slice(&buf[from_buf..]);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Changes the `IEEE_754_TOTAL_ORDER` of the footer's `columns` column orders, at the end of
/// `file`, to `TYPE_DEFINED_ORDER`. A footer that does not end as expected is left unchanged and
/// gives `false`.
fn declare_type_defined_order(file: &mut [u8], columns: usize) -> bool {
    // The list header: its size in the high bits and the struct type (12) in the low bits, or
    // 0xf0 | 12 and the size as a varint for lists of 15 or more.
    let mut header = if columns < 15 { vec![(columns as u8) << 4 | 12] } else { vec![0xfc] };
    if columns >= 15 {
        let mut n = columns;
        while n >= 0x80 {
            header.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        header.push(n as u8);
    }
    let Some(stop) = file.len().checked_sub(END) else { return false };
    let Some(orders) = stop.checked_sub(3 * columns) else { return false };
    let Some(start) = orders.checked_sub(header.len()) else { return false };
    if file[stop] != 0 || file[start..orders] != header[..] || file[file.len() - 4..] != *b"PAR1" {
        return false;
    }
    for i in (orders..stop).step_by(3) {
        if file[i..i + 3] == IEEE_754_TOTAL_ORDER {
            file[i..i + 3].copy_from_slice(&TYPE_DEFINED);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A footer of `orders` (as `columns` unions) and its end.
    fn footer(columns: usize) -> Vec<u8> {
        let mut f = vec![0x19]; // field 7: list
        // The list header: the size in the high bits below 15, else 0xfc and the size as a varint.
        if columns < 15 {
            f.push((columns as u8) << 4 | 12);
        } else {
            f.push(0xfc);
            let mut n = columns;
            while n >= 0x80 {
                f.push((n & 0x7f) as u8 | 0x80);
                n >>= 7;
            }
            f.push(n as u8);
        }
        for i in 0..columns {
            f.extend(if i % 3 == 1 { IEEE_754_TOTAL_ORDER } else { TYPE_DEFINED });
        }
        f.extend([0, 7, 0, 0, 0]);
        f.extend(b"PAR1");
        f
    }

    #[test]
    fn float_columns_declare_the_type_defined_order() {
        for columns in [1, 3, 14, 15, 100, 127, 128, 130, 300, 16_384] {
            let mut f = footer(columns);
            assert!(declare_type_defined_order(&mut f, columns));
            assert!(!f.windows(3).any(|w| w == IEEE_754_TOTAL_ORDER), "{columns} columns");
            assert_eq!(f.len(), footer(columns).len());
        }
    }

    #[test]
    fn unexpected_footer_is_left_unchanged() {
        let mut f = footer(3);
        let before = f.clone();
        assert!(!declare_type_defined_order(&mut f, 4));
        assert_eq!(f, before);
        let n = f.len();
        f[n - 1] = b'X';
        let before = f.clone();
        assert!(!declare_type_defined_order(&mut f, 3));
        assert_eq!(f, before);
    }

    #[test]
    fn writer_rewrites_the_tail_of_any_write_pattern() {
        let mut file: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        file.extend(footer(20));
        let mut expected = file.clone();
        let at = expected.len() - footer(20).len();
        assert!(declare_type_defined_order(&mut expected[at..], 20));
        for step in [1, 7, 64, 5000, 100_000] {
            let mut out = Vec::new();
            let mut w = ColumnOrderWriter::new(&mut out);
            w.set_columns(20);
            for chunk in file.chunks(step) {
                w.write_all(chunk).unwrap();
            }
            w.finish().unwrap();
            assert_eq!(out, expected, "step {step}");
        }
    }
}
