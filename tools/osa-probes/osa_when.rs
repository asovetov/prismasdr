// Проба: проверить, не в «занятом» ли состоянии прибор, когда мы просим поток.
#[path = "../src/osa103.rs"]
mod osa103;

fn main() {
    match osa103::Osa::open_all() {
        Ok(osa) => {
            let mut raw = vec![0u8; 4096];
            let mut sizes = std::collections::BTreeMap::new();
            let t0 = std::time::Instant::now();
            while t0.elapsed().as_millis() < 600 {
                if let Ok((n, false)) = osa.read_chunk(&mut raw, 50) {
                    *sizes.entry(n).or_insert(0usize) += 1;
                }
            }
            eprintln!("открылось; за 0.6 с: {sizes:?}");
        }
        Err(e) => eprintln!("не открылось: {e}"),
    }
}
