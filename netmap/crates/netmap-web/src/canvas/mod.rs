//! Graph canvas: pure helpers (view transform, hit-testing, label culling,
//! colours, saved positions, worker protocol) with native tests, plus the
//! thin web glue (`engine` shared by `graph_view` and `networks_view`,
//! `worker_bridge`).

pub mod bridge_state;
pub mod engine;
pub mod graph_view;
pub mod hit;
pub mod labels;
pub mod model;
pub mod networks_geom;
pub mod networks_scene;
pub mod networks_view;
pub mod palette;
pub mod pins;
pub mod protocol;
pub mod store;
pub mod view;
pub mod worker_bridge;
pub mod worker_core;

pub use graph_view::{GraphView, HoverInfo, HoverKind};
pub use networks_view::NetworksView;
