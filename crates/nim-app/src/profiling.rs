//! Profiling with Tracy, in builds made with `--features tracy`.
//! Every NIM span becomes a zone; other crates send warnings only.

use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::format::DefaultFields;
use tracing_subscriber::registry::LookupSpan;

/// Span fields go into the zone's text, not its name, so a zone keeps one name and
/// Tracy's statistics add up its calls.
#[derive(Default)]
struct Profiling(DefaultFields);

impl tracing_tracy::Config for Profiling {
    type Formatter = DefaultFields;

    fn formatter(&self) -> &Self::Formatter {
        &self.0
    }

    fn format_fields_in_zone_name(&self) -> bool {
        false
    }
}

/// The Tracy layer. Starts the Tracy client, which waits for a viewer on localhost.
pub fn layer<S>() -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    // A prefix match: covers every nim crate.
    let targets = Targets::new()
        .with_target("nim", Level::TRACE)
        .with_target("nexus_instance_manager", Level::TRACE)
        .with_default(Level::WARN);
    tracing_tracy::TracyLayer::new(Profiling::default()).with_filter(targets)
}
