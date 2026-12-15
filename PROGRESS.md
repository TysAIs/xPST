chunk 1 started, branch feat/m1-3-delete-readback, base 84287998576adbf62ab4cc5314166351e9d3cffc
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 1, test: cargo test -p xpst-provider-youtube --test readback = 3 passed; full crate = all passed
chunk 2, commit: see git log (this commit), test: cargo test -p xpst-provider-youtube = 73 passed (3 delete, 5 upload_c04, 40 upload_protocol, 3 readback, 13 mode_and_capability, 4 live_transport, 5 unit); cargo test -p xpst-publish = all passed (28 tranche6_providers)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 3, commit: see git log (this commit), test: cargo test -p xpst-provider-youtube = 78 passed (5 retry_c3 new, 40 upload_protocol, 5 upload_c04, 3 delete, 3 readback, 13 mode_and_capability, 4 live_transport, 5 unit); cargo test -p xpst-publish = all passed; H-10 rg empty
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 3b, commit: see git log (this commit), test: cargo test -p xpst-provider-youtube = 89 passed (11 retry_c3b new, 5 retry_c3, 40 upload_protocol, 5 upload_c04, 3 delete, 3 readback, 13 mode_and_capability, 4 live_transport, 5 unit); cargo test -p xpst-publish = 198 passed (incl. 1 new FileMedia held-fd test)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 4, commit: see git log (this commit), test: cargo test -p xpst-provider-x = 131 passed (75 unit, 43 publish_path incl. extended shape-coverage, 6 readback_delete new, 5 live_transport, 2 oauth1_vectors); cargo test -p xpst-publish = 198 passed (baseline 198, no regressions)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 5, commit: see git log (this commit), test: cargo test -p xpst-provider-x = 139 passed (75 unit, 43 publish_path, 8 rate_limit_c09 new, 6 readback_delete, 5 live_transport, 2 oauth1_vectors); cargo test -p xpst-publish = 199 passed (baseline 198 + 1 new x_rate_limit_c09 adapter test)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 6, commit: see git log (this commit), test: cargo test -p xpst-provider-instagram = 131 passed (68 unit incl. 1 new capability, 15 readback_delete new, 30 publish, 13 unconfirmed, 5 live_transport); cargo test -p xpst-publish = 204 passed (baseline 199 + 5 new instagram_readback_delete)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 7, commit: see git log (this commit), test: cargo test -p xpst-provider-bluesky = 70 passed (11 unit incl. 1 new 404-classify, 10 readback_delete_c7 new, 12 outcomes, 20 publish, 7 pure, 5 unconfirmed, 4 live_transport, 1 doc); cargo test -p xpst-publish = 211 passed (baseline 204 + 7 new bluesky_readback_delete); fmt+clippy clean on both crates
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 8, commit: see git log (this commit), test: cargo test -p xpst-provider-bluesky = 77 passed (12 unit incl. 1 new C-11 conflict classify, 6 idempotent_c8 new, 4 live_transport incl. putRecord wire, 10 readback_delete_c7, 12 outcomes, 20 publish, 7 pure, 5 unconfirmed, 1 doc); cargo test -p xpst-publish = 212 passed (baseline 211 + 1 new bluesky_idempotent_c8); fmt+clippy clean on both crates
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 9, commit: see git log (this commit), test: cargo test -p xpst-provider-bluesky = 91 passed (14 rate_limit_c9 new, 12 unit, 6 idempotent_c8, 4 live_transport, 12 outcomes, 20 publish, 7 pure, 10 readback_delete_c7, 5 unconfirmed, 1 doc); cargo test -p xpst-publish = 213 passed (baseline 212 + 1 new bluesky_images_c9); fmt+clippy clean on both crates
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
chunk 10 (C10 final), commit: see git log (this commit), test: cargo test -p xpst-provider-bluesky = 100 passed (+3 delete_ownership_c10); -p xpst-publish = 220 passed (+7 delete_c10); -p xpst-state = 94 passed (+1 anchored-match); -p xpst-pipeline = 35, -p xpst-provider-x = 139, -p xpst-provider-instagram = 131, -p xpst-surface = 172, all 0 failed; cargo check --workspace --all-targets clean; fmt --check clean; clippy clean on touched crates (pre-existing xpst-provider-x test lint untouched, see producer report)
state.json before: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
state.json after: 25b04c1bc4a68a8f5d520103036d2431e65d8e6d07b665d6b903eb79e8b8a60d
