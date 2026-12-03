//! A client for the WebDriver BiDi protocol.

pub use crate::conn::{
    Command, CommandError, Connection, Empty, PendingResponse,
};
pub use crate::events::{Event, EventMessage, Events};

pub mod conn;
pub mod events;
pub mod protocol;
pub mod remote_value;
pub mod webdriver;
