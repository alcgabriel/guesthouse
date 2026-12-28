//! Multi-client host broker for `agent.sock` v2.

#![cfg(unix)]

pub mod broker;
mod mailbox;
pub mod mock;
pub mod scheduler;

pub use broker::{Broker, BrokerConfig, BrokerHandle};
pub use mock::run_mock_guest;
pub use scheduler::RoundRobinQueue;
