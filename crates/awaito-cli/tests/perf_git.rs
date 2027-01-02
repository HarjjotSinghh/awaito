//! Run the same release test before and after the change in a stable checkout.
use awaito_cli::evidence::collect_git_info;
use std::time::Instant;

#[test]
#[ignore = "release timing on the current repository"]
fn repository_refresh() {
    let cwd = env!("CARGO_MANIFEST_DIR");
    let branch = collect_git_info(cwd, None).branch.unwrap();
    for base in [None, Some(branch.as_str())] {
        let expected = collect_git_info(cwd, base);
        assert!(expected.is_repo);
        let mut samples = Vec::new();
        for _ in 0..51 {
            let start = Instant::now();
            let actual = collect_git_info(cwd, base);
            samples.push(start.elapsed());
            assert_eq!(actual, expected);
        }
        samples.sort();
        eprintln!(
            "base={:?} commits={} n=51 median={:?} p95={:?}",
            expected.base_ref, expected.commits_since_base, samples[25], samples[48]
        );
    }
}
