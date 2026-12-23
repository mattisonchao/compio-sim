//! A queue of records in one file: the example of the crash-recovery
//! skill. A record is durable once [`Queue::append`] returns, so a caller
//! may acknowledge it then; a power loss keeps every such record.

mod queue;

pub use self::queue::Queue;
