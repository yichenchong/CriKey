// Mirror the root consumer's fold using only completed catalog search and
// actual provider summaries; no test-supplied failure or completion states.
fn fallback_from_search(
    search: &crikey_app::SearchService,
    query: &str,
    summaries: &[crikey_app::OrdinarySearchSummary],
) -> crikey_app::FallbackSearch {
    use crikey_app::OrdinaryProviderState;

    let count = 1 + summaries
        .iter()
        .map(|summary| summary.providers.len())
        .sum::<usize>();
    let mut fallback = crikey_app::FallbackSearch::new(query.to_owned(), count).unwrap();
    fallback
        .update(
            0,
            if search.results().is_empty() {
                OrdinaryProviderState::Empty
            } else {
                OrdinaryProviderState::Matches
            },
        )
        .unwrap();
    for (index, provider) in summaries
        .iter()
        .flat_map(|summary| &summary.providers)
        .enumerate()
    {
        fallback.update(index + 1, provider.state).unwrap();
    }
    fallback
}
