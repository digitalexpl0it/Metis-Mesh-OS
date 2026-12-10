use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::constants::rsp;

/// Queued outbound message frames delivered via `SYNC_NEXT_MESSAGE`.
pub struct OfflineMsgQueue {
    frames: VecDeque<Vec<u8>>,
}

impl OfflineMsgQueue {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::new(),
        }
    }

    pub fn push(&mut self, frame: Vec<u8>) {
        if self.frames.len() >= super::types::OFFLINE_QUEUE_CAP {
            if let Some(pos) = self.frames.iter().position(|f| is_channel_msg(f)) {
                self.frames.remove(pos);
            }
        }
        if self.frames.len() < super::types::OFFLINE_QUEUE_CAP {
            self.frames.push_back(frame);
        }
    }

    pub fn pop(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

impl Default for OfflineMsgQueue {
    fn default() -> Self {
        Self::new()
    }
}

fn is_channel_msg(frame: &[u8]) -> bool {
    matches!(
        frame.first().copied(),
        Some(
            rsp::CHANNEL_MSG_RECV
                | rsp::CHANNEL_MSG_RECV_V3
                | rsp::CHANNEL_DATA_RECV
        )
    )
}