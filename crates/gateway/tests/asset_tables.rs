#[test]
fn generated_tables_embed_assets_next_to_the_module() {
    let web = include_str!(concat!(env!("OUT_DIR"), "/webui_assets.rs"));
    let sidecars = include_str!(concat!(env!("OUT_DIR"), "/sidecar_assets.rs"));
    // The placeholder dashboard also has an index. Sidecars may be disabled.
    let include = "include_bytes!(\"";
    assert!(web.contains(include));
    for table in [web, sidecars] {
        for entry in table.split(include).skip(1) {
            let (name, _) = entry.split_once("\")").unwrap();
            assert!(!name.contains('/'), "non-local asset path {name}");
        }
    }
}
