// SPDX-License-Identifier: MIT
//! Bit masks, field extraction and insertion, and value types with named
//! bit fields (clean-room spec 04, part B).
//!
//! The mask builders are `const fn`s: used in a constant, reversed or
//! out-of-range positions are a compile-time error. Extraction never fails;
//! insertion reports a value that does not fit instead of truncating it.

/// A field value did not fit in its field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FieldOverflow;

/// A field holds a bit pattern that is not one of its enumeration's values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BadValue(pub u64);

/// The mask of bits `lo..=hi` of a 32-bit value.
///
/// Panics (a compile-time error in a constant) when `hi < lo` or `hi > 31`.
pub const fn mask32(hi: u32, lo: u32) -> u32 {
    assert!(hi < 32 && lo <= hi, "bit positions reversed or out of range");
    (u32::MAX >> (31 - hi)) & (u32::MAX << lo)
}

/// The mask of bits `lo..=hi` of a 64-bit value.
///
/// Panics (a compile-time error in a constant) when `hi < lo` or `hi > 63`.
pub const fn mask64(hi: u32, lo: u32) -> u64 {
    assert!(hi < 64 && lo <= hi, "bit positions reversed or out of range");
    (u64::MAX >> (63 - hi)) & (u64::MAX << lo)
}

/// The field selected by `mask`, shifted down to bit 0.
pub const fn get64(value: u64, mask: u64) -> u64 {
    if mask == 0 { 0 } else { (value & mask) >> mask.trailing_zeros() }
}

/// `value` with the field selected by `mask` replaced by `field`, or an
/// error when `field` has bits outside the field's width.
pub const fn set64(value: u64, mask: u64, field: u64) -> Result<u64, FieldOverflow> {
    if mask == 0 {
        return if field == 0 { Ok(value) } else { Err(FieldOverflow) };
    }
    let shift = mask.trailing_zeros();
    if field > mask >> shift {
        return Err(FieldOverflow);
    }
    Ok((value & !mask) | (field << shift))
}

/// The field selected by `mask`, shifted down to bit 0.
pub const fn get32(value: u32, mask: u32) -> u32 {
    get64(value as u64, mask as u64) as u32
}

/// `value` with the field selected by `mask` replaced by `field`, or an
/// error when `field` does not fit.
pub const fn set32(value: u32, mask: u32, field: u32) -> Result<u32, FieldOverflow> {
    match set64(value as u64, mask as u64, field as u64) {
        Ok(v) => Ok(v as u32),
        Err(e) => Err(e),
    }
}

/// An enumeration stored in a bit field.
pub trait BitEnum: Copy + Sized {
    /// The enumerator with this bit pattern, if any.
    fn from_bits(bits: u64) -> Option<Self>;
    /// This enumerator's bit pattern.
    fn to_bits(self) -> u64;
}

/// Declare an enumeration usable as a bit-field type: a fieldless `enum`
/// with explicit values, implementing [`BitEnum`].
///
/// ```
/// use mos_core::bits::BitEnum;
/// mos_core::bitenum! { pub enum Mode { Off = 0, On = 1 } }
/// assert_eq!(Mode::from_bits(1), Some(Mode::On));
/// assert_eq!(Mode::from_bits(2), None);
/// assert_eq!(Mode::Off.to_bits(), 0);
/// ```
#[macro_export]
macro_rules! bitenum {
    ($(#[$m:meta])* $vis:vis enum $name:ident { $($(#[$vm:meta])* $var:ident = $val:expr),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        $vis enum $name { $($(#[$vm])* $var = $val),+ }
        impl $crate::bits::BitEnum for $name {
            fn from_bits(bits: u64) -> Option<Self> {
                $(if bits == $val { return Some($name::$var); })+
                None
            }
            fn to_bits(self) -> u64 {
                self as u64
            }
        }
    };
}

/// Declare a value type over an unsigned integer with named bit fields.
///
/// Each field gives a getter and a builder-style setter. Field kinds:
///
/// - `name, set_name: bool = BIT;` a single flag;
/// - `name, set_name: uint TYPE = HI..LO;` an unsigned number of bits
///   `LO..=HI`, read as `TYPE`; setting a value too wide is an error;
/// - `name, set_name: enum TYPE = HI..LO;` a [`BitEnum`]; reading a bit
///   pattern that is not an enumerator is an error.
///
/// ```
/// use mos_core::bits::FieldOverflow;
/// mos_core::bitfield! {
///     pub struct Ctl(u32);
///     enable, set_enable: bool = 0;
///     level, set_level: uint u8 = 4..1;
/// }
/// let ctl = Ctl::new().set_enable(true).set_level(5).unwrap();
/// assert_eq!(ctl.raw(), 0b0_1011);
/// assert!(ctl.enable());
/// assert_eq!(ctl.level(), 5);
/// assert_eq!(ctl.set_level(16), Err(FieldOverflow));
/// ```
#[macro_export]
macro_rules! bitfield {
    ($(#[$m:meta])* $vis:vis struct $name:ident($raw:ty); $($fields:tt)*) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
        $vis struct $name(pub $raw);
        impl $name {
            /// The value with every bit clear.
            pub const fn new() -> Self {
                $name(0)
            }
            /// The raw bits.
            pub const fn raw(self) -> $raw {
                self.0
            }
            $crate::bitfield!(@fields $raw; $($fields)*);
        }
        impl From<$raw> for $name {
            fn from(raw: $raw) -> Self {
                $name(raw)
            }
        }
    };
    (@fields $raw:ty;) => {};
    (@fields $raw:ty; $(#[$m:meta])* $get:ident, $set:ident: bool = $bit:expr; $($rest:tt)*) => {
        $(#[$m])*
        pub const fn $get(self) -> bool {
            (self.0 >> $bit) & 1 == 1
        }
        /// Set or clear this flag.
        pub const fn $set(self, on: bool) -> Self {
            const _: () = assert!($bit < <$raw>::BITS);
            let bit: $raw = 1 << $bit;
            Self(if on { self.0 | bit } else { self.0 & !bit })
        }
        $crate::bitfield!(@fields $raw; $($rest)*);
    };
    (@fields $raw:ty; $(#[$m:meta])* $get:ident, $set:ident: uint $t:ty = $hi:literal..$lo:literal; $($rest:tt)*) => {
        $(#[$m])*
        pub const fn $get(self) -> $t {
            const _: () = assert!($hi - $lo < <$t>::BITS);
            $crate::bits::get64(self.0 as u64, $crate::bits::mask64($hi, $lo)) as $t
        }
        /// Set this field; an error when the value does not fit.
        pub const fn $set(self, v: $t) -> Result<Self, $crate::bits::FieldOverflow> {
            const _: () = assert!($hi < <$raw>::BITS);
            match $crate::bits::set64(self.0 as u64, $crate::bits::mask64($hi, $lo), v as u64) {
                Ok(r) => Ok(Self(r as $raw)),
                Err(e) => Err(e),
            }
        }
        $crate::bitfield!(@fields $raw; $($rest)*);
    };
    (@fields $raw:ty; $(#[$m:meta])* $get:ident, $set:ident: enum $t:ty = $hi:literal..$lo:literal; $($rest:tt)*) => {
        $(#[$m])*
        pub fn $get(self) -> Result<$t, $crate::bits::BadValue> {
            let bits = $crate::bits::get64(self.0 as u64, $crate::bits::mask64($hi, $lo));
            <$t as $crate::bits::BitEnum>::from_bits(bits).ok_or($crate::bits::BadValue(bits))
        }
        /// Set this field; an error when the enumerator does not fit.
        pub fn $set(self, v: $t) -> Result<Self, $crate::bits::FieldOverflow> {
            const _: () = assert!($hi < <$raw>::BITS);
            let bits = <$t as $crate::bits::BitEnum>::to_bits(v);
            $crate::bits::set64(self.0 as u64, $crate::bits::mask64($hi, $lo), bits).map(|r| Self(r as $raw))
        }
        $crate::bitfield!(@fields $raw; $($rest)*);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: u32 = mask32(0, 0);
    const TOP: u64 = mask64(63, 63);

    #[test]
    fn masks_at_the_edges() {
        assert_eq!(LOW, 1);
        assert_eq!(mask32(31, 31), 0x8000_0000);
        assert_eq!(mask32(31, 0), u32::MAX);
        assert_eq!(mask32(7, 4), 0xf0);
        assert_eq!(TOP, 1 << 63);
        assert_eq!(mask64(63, 0), u64::MAX);
        assert_eq!(mask64(0, 0), 1);
        assert_eq!(mask64(39, 32), 0xff_0000_0000);
    }

    #[test]
    #[should_panic(expected = "reversed")]
    fn reversed_positions_are_refused() {
        let (hi, lo) = (core::hint::black_box(3), 4);
        mask32(hi, lo);
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn positions_past_the_top_are_refused() {
        mask64(core::hint::black_box(64), 0);
    }

    #[test]
    fn extract_and_insert_round_trip() {
        let m = mask64(11, 4);
        for f in [0u64, 1, 0x5a, 0xff] {
            let v = set64(0xdead_beef_0000_000f, m, f).unwrap();
            assert_eq!(get64(v, m), f);
            assert_eq!(v & !m, 0xdead_beef_0000_000f & !m, "other bits are kept");
        }
        assert_eq!(set64(0, m, 0x100), Err(FieldOverflow));
        assert_eq!(set32(0xffff_ffff, mask32(31, 28), 0x3), Ok(0x3fff_ffff));
        assert_eq!(set32(0, mask32(1, 0), 4), Err(FieldOverflow));
        assert_eq!(get32(0x1234_5678, mask32(15, 8)), 0x56);
        // an empty mask holds only zero
        assert_eq!(get64(u64::MAX, 0), 0);
        assert_eq!(set64(7, 0, 0), Ok(7));
        assert_eq!(set64(7, 0, 1), Err(FieldOverflow));
        // full width
        assert_eq!(set64(0, u64::MAX, u64::MAX), Ok(u64::MAX));
    }

    crate::bitenum! {
        /// A test enumeration with a gap.
        pub enum Kind { A = 0, B = 1, D = 3 }
    }

    crate::bitfield! {
        /// A test register.
        pub struct Reg(u32);
        /// bit 0
        on, set_on: bool = 0;
        /// bits 1..=4
        level, set_level: uint u8 = 4..1;
        /// bits 30..=31
        kind, set_kind: enum Kind = 31..30;
    }

    #[test]
    fn declared_fields_read_and_write() {
        let r = Reg::new().set_on(true).set_level(9).unwrap().set_kind(Kind::D).unwrap();
        assert_eq!(r.raw(), 0xc000_0013);
        assert!(r.on());
        assert_eq!(r.level(), 9);
        assert_eq!(r.kind(), Ok(Kind::D));
        assert!(!r.set_on(false).on());
        assert_eq!(r.set_level(16), Err(FieldOverflow));
        assert_eq!(Reg::from(0x8000_0000).kind(), Err(BadValue(2)));
        assert_eq!(Reg::default().kind(), Ok(Kind::A));
        assert_eq!(Kind::from_bits(1), Some(Kind::B));
        assert_eq!(Kind::B.to_bits(), 1);
    }
}
