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

//! Play a Snapcast stream on AirPlay 2 receivers.

pub mod airplay;
pub mod artwork;
pub mod audio;
pub mod config;
pub mod control;
pub mod discovery;
pub mod health;
pub mod idle;
pub mod manager;
pub mod metadata;
pub mod playback;
pub mod schedule;
pub mod snapcast;
pub mod timeline;
pub mod volume;
