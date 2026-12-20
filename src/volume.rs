// Copyright (c) 2026 Jan Holthuis <jan.holthuis@rub.de>
//
// This program is free software: you can redistribute it and/or modify it under the terms of the
// GNU General Public License as published by the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with this program. If
// not, see <https://www.gnu.org/licenses/>.
//
// SPDX-License-Identifier: GPL-3.0

//! Mapping the Snapcast volume to the AirPlay volume (R-23).

/// Quietest AirPlay volume above mute, in dB.
const MIN_DB: f64 = -30.0;

/// AirPlay's volume for mute, in dB.
pub const MUTE_DB: f64 = -144.0;

/// The AirPlay volume in dB for a Snapcast volume of `percent`, scaled so that 100 % is `max`
/// percent of the receiver's range. 0 % is AirPlay mute; above that, the volume is linear in dB
/// from −30 dB to 0 dB.
#[must_use]
pub fn airplay_db(percent: u16, max: u16) -> f64 {
    let scaled = f64::from(percent.min(100)) * f64::from(max.min(100)) / 100.0;
    if scaled <= 0.0 {
        MUTE_DB
    } else {
        MIN_DB - MIN_DB * scaled / 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_range() {
        assert!((airplay_db(100, 100) - 0.0).abs() < 1e-9);
        assert!((airplay_db(50, 100) - -15.0).abs() < 1e-9);
        assert!((airplay_db(1, 100) - -29.7).abs() < 1e-9);
        assert!((airplay_db(0, 100) - MUTE_DB).abs() < 1e-9);
    }

    #[test]
    fn capped_by_the_maximum() {
        assert!((airplay_db(100, 20) - -24.0).abs() < 1e-9);
        assert!((airplay_db(50, 20) - -27.0).abs() < 1e-9);
        assert!((airplay_db(0, 20) - MUTE_DB).abs() < 1e-9);
        assert!((airplay_db(200, 100) - 0.0).abs() < 1e-9, "clamped");
    }
}
