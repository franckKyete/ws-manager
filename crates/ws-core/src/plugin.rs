//! The seam between the daemon loop and the plugin host. The host lives above `ws-core`
//! (it depends on this crate), so the loop only knows this trait, never manifests or sockets.

pub trait PluginRuntime {
    /// Called once before the first tick.
    fn start(&mut self);
    /// Called about once a second; must be cheap when there is nothing to do.
    fn tick(&mut self);
    /// Called once on shutdown; stop everything this runtime started.
    fn shutdown(&mut self);
}
