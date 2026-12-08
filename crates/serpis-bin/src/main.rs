#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> serpis::anyhow::Result<()> {
    serpis::run()
}
