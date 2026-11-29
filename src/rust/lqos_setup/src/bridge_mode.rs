use cursive::{
    Cursive,
    view::Resizable,
    views::{Dialog, LinearLayout, RadioGroup, TextView},
};

use crate::config_builder::{BridgeMode, CURRENT_CONFIG};

/// The two v3 dataplane modes, in operator terms (card #224 follow-up #3).
pub fn bridge_mode(s: &mut Cursive) {
    let current_mode = CURRENT_CONFIG.lock().bridge_mode;

    let mut group = RadioGroup::new().on_change(|_s, mode| {
        let mut config = CURRENT_CONFIG.lock();
        config.bridge_mode = *mode;
    });
    let mut two_port_btn = group.button(
        BridgeMode::Linux,
        "Two-port bridge - one port faces the Internet, one faces your network",
    );
    let mut single_btn = group.button(
        BridgeMode::Single,
        "Single interface (on-a-stick) - one trunk port, Internet and network on separate VLANs",
    );
    match current_mode {
        BridgeMode::Single => {
            single_btn.select();
        }
        BridgeMode::Linux => {
            two_port_btn.select();
        }
    }

    let layout = LinearLayout::vertical()
        .child(TextView::new(
            "How is this shaper cabled? The DPDK bridge takes over the selected port(s).",
        ))
        .child(two_port_btn)
        .child(single_btn);

    s.add_layer(
        Dialog::around(layout)
            .title("Select Mode")
            .button("OK", |s| {
                s.pop_layer();
            })
            .full_screen(),
    );
}
