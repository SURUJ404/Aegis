//! Execution abstraction: venue interface, order state machine, paper
//! execution and position tracking.

pub mod live;
pub mod paper;
pub mod positions;
pub mod state_machine;
pub mod venue;

pub use live::{LiveCexConfig, LiveCexVenue, LiveCommand, LiveOrderRequest};
pub use paper::PaperExecutionVenue;
pub use positions::PositionManager;
pub use state_machine::{OrderStateMachine, StateError};
pub use venue::{ExecutionVenue, OrderPlacement, VenueError};

// Re-export the capability so downstream venues and dispatchers share one type.
pub use lq_risk::ApprovedOrder;
