//! Navigation channel handler.
//!
//! Receives turn-by-turn navigation data from the phone:
//! - Turn events (street name, direction, maneuver type, turn image)
//! - Distance events (meters, time, unit)
//! - Navigation status (active, inactive, rerouting)

use protobuf::{Enum, Message};

use crate::common::CommonMessage;
use crate::frame::{ChannelId, Frame};
use crate::proto::Wifi;

// ---------------------------------------------------------------------------
// Navigation data structures (what the UI will consume)
// ---------------------------------------------------------------------------

/// A maneuver direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ManeuverDirection {
    Unknown,
    Left,
    Right,
    Unspecified,
}

impl From<Wifi::maneuver_direction::Enum> for ManeuverDirection {
    fn from(v: Wifi::maneuver_direction::Enum) -> Self {
        match v {
            Wifi::maneuver_direction::Enum::LEFT => Self::Left,
            Wifi::maneuver_direction::Enum::RIGHT => Self::Right,
            Wifi::maneuver_direction::Enum::UNSPECIFIED => Self::Unspecified,
            _ => Self::Unknown,
        }
    }
}

/// A maneuver type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ManeuverType {
    Unknown,
    Depart,
    NameChange,
    SlightTurn,
    Turn,
    SharpTurn,
    UTurn,
    OnRamp,
    OffRamp,
    Fork,
    Merge,
    RoundaboutEnter,
    RoundaboutExit,
    RoundaboutEnterAndExit,
    Straight,
    FerryBoat,
    FerryTrain,
    Destination,
}

impl From<Wifi::maneuver_type::Enum> for ManeuverType {
    fn from(v: Wifi::maneuver_type::Enum) -> Self {
        match v {
            Wifi::maneuver_type::Enum::DEPART => Self::Depart,
            Wifi::maneuver_type::Enum::NAME_CHANGE => Self::NameChange,
            Wifi::maneuver_type::Enum::SLIGHT_TURN => Self::SlightTurn,
            Wifi::maneuver_type::Enum::TURN => Self::Turn,
            Wifi::maneuver_type::Enum::SHARP_TURN => Self::SharpTurn,
            Wifi::maneuver_type::Enum::U_TURN => Self::UTurn,
            Wifi::maneuver_type::Enum::ON_RAMP => Self::OnRamp,
            Wifi::maneuver_type::Enum::OFF_RAMP => Self::OffRamp,
            Wifi::maneuver_type::Enum::FORK => Self::Fork,
            Wifi::maneuver_type::Enum::MERGE => Self::Merge,
            Wifi::maneuver_type::Enum::ROUNDABOUT_ENTER => Self::RoundaboutEnter,
            Wifi::maneuver_type::Enum::ROUNDABOUT_EXIT => Self::RoundaboutExit,
            Wifi::maneuver_type::Enum::ROUNDABOUT_ENTER_AND_EXIT => Self::RoundaboutEnterAndExit,
            Wifi::maneuver_type::Enum::STRAIGHT => Self::Straight,
            Wifi::maneuver_type::Enum::FERRY_BOAT => Self::FerryBoat,
            Wifi::maneuver_type::Enum::FERRY_TRAIN => Self::FerryTrain,
            Wifi::maneuver_type::Enum::DESTINATION => Self::Destination,
            _ => Self::Unknown,
        }
    }
}

/// A distance unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DistanceUnit {
    Unknown,
    Meters,
    Kilometers,
    KilometersPartial,
    Miles,
    MilesPartial,
    Feet,
    Yards,
}

impl From<Wifi::distance_unit::Enum> for DistanceUnit {
    fn from(v: Wifi::distance_unit::Enum) -> Self {
        match v {
            Wifi::distance_unit::Enum::METERS => Self::Meters,
            Wifi::distance_unit::Enum::KILOMETERS => Self::Kilometers,
            Wifi::distance_unit::Enum::KILOMETERS_PARTIAL => Self::KilometersPartial,
            Wifi::distance_unit::Enum::MILES => Self::Miles,
            Wifi::distance_unit::Enum::MILES_PARTIAL => Self::MilesPartial,
            Wifi::distance_unit::Enum::FEET => Self::Feet,
            Wifi::distance_unit::Enum::YARDS => Self::Yards,
            _ => Self::Unknown,
        }
    }
}

/// Navigation status.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NavStatus {
    Unavailable,
    Active,
    Inactive,
    Rerouting,
}

impl From<Wifi::navigation_status::Enum> for NavStatus {
    fn from(v: Wifi::navigation_status::Enum) -> Self {
        match v {
            Wifi::navigation_status::Enum::ACTIVE => Self::Active,
            Wifi::navigation_status::Enum::INACTIVE => Self::Inactive,
            Wifi::navigation_status::Enum::REROUTING => Self::Rerouting,
            _ => Self::Unavailable,
        }
    }
}

/// A turn-by-turn navigation instruction.
#[derive(Debug, Clone)]
pub struct TurnInstruction {
    pub street_name: String,
    pub direction: ManeuverDirection,
    pub maneuver: ManeuverType,
    /// Raw image bytes for the turn arrow (typically 256×256 @ 16-bit).
    pub turn_image: Vec<u8>,
    pub roundabout_exit_number: u32,
    pub roundabout_exit_angle: u32,
}

/// Distance to the next navigation step.
#[derive(Debug, Clone)]
pub struct DistanceInfo {
    pub meters: u32,
    pub time_to_step_seconds: u32,
    pub distance_to_step_millis: u32,
    pub unit: DistanceUnit,
}

/// A navigation event received from the phone.
#[derive(Debug, Clone)]
pub enum NavEvent {
    StatusChanged(NavStatus),
    TurnInstruction(TurnInstruction),
    DistanceUpdate(DistanceInfo),
}

// ---------------------------------------------------------------------------
// Wire protocol parsing
// ---------------------------------------------------------------------------

/// Parse a navigation-channel frame into a NavEvent.
pub fn parse_nav_frame(frame: &Frame) -> Result<NavEvent, String> {
    let mut ty = [0u8; 2];
    ty.copy_from_slice(&frame.data[0..2]);
    let ty = u16::from_be_bytes(ty);

    let Some(msg_type) = Wifi::navigation_channel_message::Enum::from_i32(ty as i32) else {
        return Err(format!("Unknown navigation message 0x{:x}", ty));
    };

    match msg_type {
        Wifi::navigation_channel_message::Enum::STATUS => {
            let m = Wifi::NavigationStatus::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid NavigationStatus: {}", e))?;
            Ok(NavEvent::StatusChanged(m.status().into()))
        }
        Wifi::navigation_channel_message::Enum::TURN_EVENT => {
            let m = Wifi::NavigationTurnEvent::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid NavigationTurnEvent: {}", e))?;
            Ok(NavEvent::TurnInstruction(TurnInstruction {
                street_name: m.street_name().to_string(),
                direction: m.maneuverDirection().into(),
                maneuver: m.maneuverType().into(),
                turn_image: m.turnImage().to_vec(),
                roundabout_exit_number: m.roundaboutExitNumber(),
                roundabout_exit_angle: m.roundaboutExitAngle(),
            }))
        }
        Wifi::navigation_channel_message::Enum::DISTANCE_EVENT => {
            let m = Wifi::NavigationDistanceEvent::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid NavigationDistanceEvent: {}", e))?;
            Ok(NavEvent::DistanceUpdate(DistanceInfo {
                meters: m.meters(),
                time_to_step_seconds: m.timeToStepSeconds(),
                distance_to_step_millis: m.distanceToStepMillis(),
                unit: m.distanceUnit().into(),
            }))
        }
        Wifi::navigation_channel_message::Enum::NONE => {
            Err("NONE navigation message".into())
        }
    }
}

/// Build the NavigationChannel descriptor for service discovery.
pub fn build_nav_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut nav = Wifi::NavigationChannel::new();
    nav.set_minimum_interval_ms(1000);
    nav.set_type(Wifi::navigation_turn_type::Enum::IMAGE);

    let mut img_opts = Wifi::NavigationImageOptions::new();
    img_opts.set_width(256);
    img_opts.set_height(256);
    img_opts.set_colour_depth_bits(16);
    img_opts.set_dunno(255);
    nav.image_options = ::protobuf::MessageField::some(img_opts);

    chan.navigation_channel = ::protobuf::MessageField::some(nav);
    chan
}
