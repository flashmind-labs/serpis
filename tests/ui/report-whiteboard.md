Done: switched queue claims to optimistic locking and added webhook dedup.

**Whiteboard:** optimistic locking vs. serializable transactions under burst contention.

## Changed
- **Optimistic row claims** (`src/queue.rs:88`): replaced `SELECT FOR UPDATE` with versioned compare-and-swap.
- **Webhook idempotency check** (`src/webhook.rs:42`): rejects duplicate delivery keys.

## Checked
- **`cargo test`:** passes (42 tests).
