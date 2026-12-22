pub(super) fn assert_catalog(result: super::CatalogBuildResult) -> String {
    let super::CatalogBuildResult::Complete(build) = result else {
        panic!("ordinary catalog was discarded: {result:?}");
    };
    assert_eq!(build.items.len(), 1);
    build.items[0].label.clone()
}
