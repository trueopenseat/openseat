//! Whether a space is kept on one node, as the dispatcher's spec of it
//! says (stage 6, piece 6.3-C): a draining replica moves no browser of
//! such a space itself.

mod common;

use common::{App, Hub};
use openseat_dispatch::Gate;
use openseat_types::settings::Nodes;

#[tokio::test]
async fn whether_a_space_is_on_one_node_is_read_from_its_spec() {
    let h = Hub::new();
    h.d.allow_one_node_without_deadline();
    let any = App::request();
    // A space this node has no spec of: not known.
    assert_eq!(h.d.on_one_node(any.space), None);
    let _ = h.d.set_spec(any.space, any.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(h.d.on_one_node(any.space), Some(false));
    let one = App::request().tune(|s| s.capacity.nodes = Some(Nodes::One));
    let _ = h.d.set_spec(one.space, one.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(h.d.on_one_node(one.space), Some(true));
}
