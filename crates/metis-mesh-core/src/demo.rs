use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::battery::BatterySample;
use crate::models::{
    ChatMessage, Contact, Conversation, ConversationKind, NodeKind, TelemetrySnapshot,
};

/// 24 hours sampled every 10 minutes (145 points, 00:00 through 24:00).
///
/// Shape: unplugged discharge from 100% down to 24%, a charge session from
/// 12:00 to 17:00 that tops out at 100%, then a slow discharge to 84% (the
/// current demo reading). Sleep has periodic overnight wake-ups and a daytime
/// active window.
pub fn initial_battery_history() -> Vec<BatterySample> {
    // Hourly percentage waypoints from 00:00 through 24:00.
    const HOURLY_PCT: [u8; 25] = [
        100, 95, 90, 84, 78, 72, 65, 58, 50, 43, 36, 30, 24, 40, 58, 76, 92, 100, 97, 94, 92, 90,
        88, 86, 84,
    ];

    (0..=144usize)
        .map(|slot| {
            let hour = slot / 6;
            let sub = slot % 6;
            let pct = if hour >= 24 {
                HOURLY_PCT[24]
            } else {
                let a = i32::from(HOURLY_PCT[hour]);
                let b = i32::from(HOURLY_PCT[hour + 1]);
                (a + ((b - a) * sub as i32) / 6).clamp(0, 100) as u8
            };
            let charging = (72..=102).contains(&slot); // 12:00..=17:00
            let i = slot as u32;
            let awake = i % 12 == 0 || ((42..=132).contains(&i) && i % 5 != 4);
            let screen_on = awake && (48..=126).contains(&i) && i % 3 != 0;

            BatterySample {
                pct,
                charging,
                awake,
                screen_on,
            }
        })
        .collect()
}

pub fn initial_telemetry() -> TelemetrySnapshot {
    TelemetrySnapshot {
        rssi_dbm: -84,
        snr_db: 7.5,
        nodes_heard: 24,
        repeaters_heard: 6,
        airtime_pct: 4,
        battery_mv: 4040,
        battery_pct: 84,
        rx_sparkline: vec![18, 35, 22, 60, 48, 75, 40, 30, 52, 85, 64, 42],
        tx_sparkline: vec![8, 15, 10, 20, 12, 30, 18, 10, 22, 28, 16, 14],
    }
}

pub fn initial_conversations() -> Vec<Conversation> {
    vec![
        Conversation {
            id: 1,
            node_id: 101,
            title: String::from("#Public"),
            kind: ConversationKind::Channel,
            region_scope: String::from("US-West"),
            last_preview: String::from("🌲 PineRidge: @Metis signal is +9dB here!"),
            last_time: String::from("11:14"),
            unread: 3,
            has_mention: true,
        },
        Conversation {
            id: 2,
            node_id: 102,
            title: String::from("#TrailOps"),
            kind: ConversationKind::Channel,
            region_scope: String::from("Sierra"),
            last_preview: String::from("🏔️ SummitR1: Camp coords 38.7521, -121.2880"),
            last_time: String::from("10:58"),
            unread: 1,
            has_mention: false,
        },
        Conversation {
            id: 3,
            node_id: 103,
            title: String::from("#Emergency"),
            kind: ConversationKind::Channel,
            region_scope: String::from("Default"),
            last_preview: String::from("Net check complete. All repeaters green."),
            last_time: String::from("09:15"),
            unread: 0,
            has_mention: false,
        },
        Conversation {
            id: 4,
            node_id: 104,
            title: String::from("BaseRoom"),
            kind: ConversationKind::Channel,
            region_scope: String::from("Local"),
            last_preview: String::from("Room server synced 14 msgs."),
            last_time: String::from("Yesterday"),
            unread: 0,
            has_mention: false,
        },
        Conversation {
            id: 10,
            node_id: 201,
            title: String::from("🌲 PineRidge"),
            kind: ConversationKind::Dm,
            region_scope: String::new(),
            last_preview: String::from("Meet at north trailhead in 20m?"),
            last_time: String::from("11:15"),
            unread: 2,
            has_mention: false,
        },
        Conversation {
            id: 11,
            node_id: 202,
            title: String::from("⚡ AlexK"),
            kind: ConversationKind::Dm,
            region_scope: String::new(),
            last_preview: String::from("Shared meshcore://contact/Tahoe_R2"),
            last_time: String::from("10:42"),
            unread: 0,
            has_mention: false,
        },
        Conversation {
            id: 12,
            node_id: 203,
            title: String::from("🛰️ NovaMesh"),
            kind: ConversationKind::Dm,
            region_scope: String::new(),
            last_preview: String::from("Copy that, 2 hops via SummitR1."),
            last_time: String::from("09:50"),
            unread: 0,
            has_mention: false,
        },
    ]
}

pub fn initial_messages() -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            id: 1,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("Morning everyone! Testing 915MHz narrow preset on #Public."),
            timestamp: String::from("11:08"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::from("👍"),
        },
        ChatMessage {
            id: 2,
            conversation_id: 1,
            sender_node_id: 1,
            sender_name: String::from("Metis"),
            body: String::from("Loud and clear from Roseville!"),
            timestamp: String::from("11:10"),
            hops: 0,
            outgoing: true,
            status: String::from("Delivered"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 3,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("@Metis signal is +9dB here! Drop pin 38.7521, -121.2880"),
            timestamp: String::from("11:14"),
            hops: 2,
            outgoing: false,
            status: String::from("2 hops"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 5,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("Weekend net is moving — join meshcore://channel/#WeekendNet"),
            timestamp: String::from("11:16"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 6,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("Ops crew only: meshcore://channel/OpsRoom/8b3387e9c5cdea6ac9e5edbaa115cd72"),
            timestamp: String::from("11:17"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 7,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("New ridge repeater is live — add it: <3f9a1c44d2e84b07a5c6d8e9f0a1b2c43f9a1c44d2e84b07a5c6d8e9f0a1b2c4>"),
            timestamp: String::from("11:18"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 8,
            conversation_id: 1,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("My contact card: meshcore://contact/add?name=Pine_Ridge&public_key=7c1d9e02a4b84f6c8d0e3a5b7c9d1f207c1d9e02a4b84f6c8d0e3a5b7c9d1f20&type=1"),
            timestamp: String::from("11:19"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::new(),
        },
        ChatMessage {
            id: 4,
            conversation_id: 10,
            sender_node_id: 201,
            sender_name: String::from("🌲 PineRidge"),
            body: String::from("Meet at north trailhead in 20m? Also add meshcore://contact/Tahoe_R2"),
            timestamp: String::from("11:15"),
            hops: 1,
            outgoing: false,
            status: String::from("1 hop"),
            reaction: String::new(),
        },
    ]
}

pub fn initial_contacts() -> Vec<Contact> {
    let mut list = vec![
        Contact {
            node_id: 201,
            name: String::from("🌲 PineRidge"),
            kind: NodeKind::Companion,
            favorite: true,
            saved: true,
            rssi_dbm: -78,
            snr_db: 9.2,
            hops: 1,
            last_heard: String::from("1m ago"),
            lat: Some(38.7521),
            lon: Some(-121.2880),
        },
        Contact {
            node_id: 202,
            name: String::from("⚡ AlexK"),
            kind: NodeKind::Companion,
            favorite: true,
            saved: true,
            rssi_dbm: -86,
            snr_db: 6.5,
            hops: 1,
            last_heard: String::from("4m ago"),
            lat: Some(38.7610),
            lon: Some(-121.2740),
        },
        Contact {
            node_id: 301,
            name: String::from("🏔️ SummitR1"),
            kind: NodeKind::Repeater,
            favorite: true,
            saved: true,
            rssi_dbm: -71,
            snr_db: 11.0,
            hops: 0,
            last_heard: String::from("Just now"),
            lat: Some(38.8040),
            lon: Some(-121.2100),
        },
        Contact {
            node_id: 302,
            name: String::from("📡 FoothillR2"),
            kind: NodeKind::Repeater,
            favorite: false,
            saved: true,
            rssi_dbm: -94,
            snr_db: 2.8,
            hops: 1,
            last_heard: String::from("6m ago"),
            lat: Some(38.7120),
            lon: Some(-121.3120),
        },
        Contact {
            node_id: 401,
            name: String::from("🏠 BaseRoom"),
            kind: NodeKind::Room,
            favorite: true,
            saved: true,
            rssi_dbm: -82,
            snr_db: 8.0,
            hops: 1,
            last_heard: String::from("2m ago"),
            lat: None,
            lon: None,
        },
        Contact {
            node_id: 203,
            name: String::from("🛰️ NovaMesh"),
            kind: NodeKind::Companion,
            favorite: false,
            saved: true,
            rssi_dbm: -98,
            snr_db: -1.5,
            hops: 2,
            last_heard: String::from("12m ago"),
            lat: Some(38.7390),
            lon: Some(-121.2510),
        },
    ];

    // Populate additional discovered nodes to demonstrate smooth virtualized scrolling
    // with zero artificial cap or truncation.
    for i in 1..=36u32 {
        let kind = match i % 5 {
            0 => NodeKind::Repeater,
            4 => NodeKind::Room,
            _ => NodeKind::Companion,
        };
        list.push(Contact {
            node_id: 500 + i,
            name: alloc::format!("Node-{:02}", i),
            kind,
            favorite: false,
            saved: i <= 10,
            rssi_dbm: -80 - (i as i16 % 32),
            snr_db: 8.0 - (i as f32 * 0.25),
            hops: (i % 4) as u8,
            last_heard: alloc::format!("{}m ago", i + 2),
            lat: None,
            lon: None,
        });
    }

    list
}
