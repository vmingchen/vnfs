use proptest::prelude::*;
use vfsi_core::IoResult;
use vfsi_core::internal::ManyResults;

#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultInjector, FaultScript, OpenFaultPoint};

#[test]
fn complete_results_collect_in_request_order() {
    let results = ManyResults::new(3, vec![Ok(10), Ok(20), Ok(30)]);
    assert_eq!(results.requested_len(), 3);
    assert_eq!(results.reported_len(), 3);
    assert!(results.is_complete());
    assert_eq!(results.try_collect().unwrap(), [10, 20, 30]);
}

#[test]
fn vector_position_attributes_an_index_free_backend_cause() {
    let results = ManyResults::new(
        3,
        vec![Ok(10), Err(std::io::Error::from_raw_os_error(libc::EACCES))],
    );
    let error = results.try_collect().unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().raw_os_error(), Some(libc::EACCES));
}

#[test]
fn short_success_prefix_is_a_transport_contract_error() {
    let error = ManyResults::new(3, vec![Ok(10), Ok(20)])
        .try_collect()
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
}

#[test]
fn overlong_backend_result_is_a_contract_error_not_a_panic() {
    let error = ManyResults::new(1, vec![Ok(1), Ok(2)])
        .try_collect()
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
    assert!(error.to_string().contains("2 results for 1 requests"));
}

#[test]
fn overlong_open_result_cleans_every_returned_handle() {
    let mut closed = Vec::new();
    let error = ManyResults::new(1, vec![Ok(10), Ok(20)])
        .try_collect_with_cleanup(1, |index, handle| {
            closed.push((index, *handle));
            Ok(())
        })
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
    assert_eq!(closed, [(0, 10), (1, 20)]);
}

#[test]
fn backend_cannot_override_the_callers_request_count() {
    let mut closed = Vec::new();
    let error = ManyResults::new(1, vec![Ok(10)])
        .try_collect_with_cleanup(2, |index, handle| {
            closed.push((index, *handle));
            Ok(())
        })
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
    assert!(
        error
            .to_string()
            .contains("declared 1 requests for 2 inputs")
    );
    assert_eq!(closed, [(0, 10)]);
}

#[test]
fn strict_open_policy_cleans_successful_prefix_on_failure() {
    let results = ManyResults::new(
        4,
        vec![
            Ok(10),
            Ok(20),
            Err(std::io::Error::from_raw_os_error(libc::ENOENT)),
        ],
    );
    let mut closed = Vec::new();
    let error = results
        .try_collect_with_cleanup(4, |_, handle| {
            closed.push(*handle);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(2));
    assert_eq!(closed, [10, 20]);
}

#[test]
fn strict_open_policy_cleans_successes_after_concurrent_failure() {
    // SMB may finish independent requests after an earlier request failed.
    let results = ManyResults::new(
        4,
        vec![
            Ok(10),
            Err(std::io::Error::from_raw_os_error(libc::EACCES)),
            Ok(30),
            Ok(40),
        ],
    );
    let mut closed = Vec::new();
    let error = results
        .try_collect_with_cleanup(4, |_, handle| {
            closed.push(*handle);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(closed, [10, 30, 40]);
}

#[test]
fn concurrent_failures_report_the_lowest_request_position() {
    let results = ManyResults::new(
        5,
        vec![
            Ok(10),
            Err(std::io::Error::from_raw_os_error(libc::EACCES)),
            Ok(30),
            Err(std::io::Error::from_raw_os_error(libc::ENOENT)),
            Ok(50),
        ],
    );
    let mut closed = Vec::new();
    let error = results
        .try_collect_with_cleanup(5, |index, handle| {
            closed.push((index, *handle));
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().raw_os_error(), Some(libc::EACCES));
    assert_eq!(closed, [(0, 10), (2, 30), (4, 50)]);
}

#[test]
fn cleanup_failure_does_not_mask_primary_error() {
    let results = ManyResults::new(
        2,
        vec![Ok(10), Err(std::io::Error::from_raw_os_error(libc::ENOENT))],
    );
    let error = results
        .try_collect_with_cleanup(2, |_, _| {
            Err(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "close failed",
            ))
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn short_success_prefix_is_cleaned_before_contract_error() {
    let results = ManyResults::new(3, vec![Ok(10), Ok(20)]);
    let mut closed = Vec::new();
    let error = results
        .try_collect_with_cleanup(3, |_, handle| {
            closed.push(*handle);
            Ok(())
        })
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
    assert_eq!(closed, [10, 20]);
}

#[cfg(feature = "test-faults")]
#[test]
fn fault_script_fires_once_at_the_exact_point() {
    let point = OpenFaultPoint::BeforeRegister { index: 2 };
    let script = FaultScript::one(
        point.clone(),
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected registration failure",
        ),
    );
    script
        .check(&OpenFaultPoint::BeforeRegister { index: 1 })
        .unwrap();
    let error = script.check(&point).unwrap_err();
    assert!(vfsi_core::transport_kind(&error).is_some());
    assert!(script.is_consumed());
    script.check(&point).unwrap();
    assert_eq!(script.visited().len(), 3);
}

proptest! {
    #[test]
    fn every_nfs_style_failure_index_is_preserved_and_prefix_is_cleaned(
        requested in 1usize..65,
        selector in any::<usize>(),
    ) {
        let failed = selector % requested;
        let mut outcomes: Vec<IoResult<usize>> =
            (0..failed).map(Ok).collect();
        outcomes.push(Err(std::io::Error::from_raw_os_error(libc::ENOENT)));
        let mut closed = Vec::new();
        let error = ManyResults::new(requested, outcomes)
            .try_collect_with_cleanup(requested, |_, handle| {
                closed.push(*handle);
                Ok(())
            })
            .unwrap_err();
        prop_assert_eq!(error.index(), Some(failed));
        prop_assert_eq!(closed, (0..failed).collect::<Vec<_>>());
    }

    #[test]
    fn every_smb_style_failure_cleans_successes_on_both_sides(
        requested in 1usize..65,
        selector in any::<usize>(),
    ) {
        let failed = selector % requested;
        let outcomes = (0..requested)
            .map(|index| {
                if index == failed {
                    Err(std::io::Error::from_raw_os_error(libc::EACCES))
                } else {
                    Ok(index)
                }
            })
            .collect();
        let mut closed = Vec::new();
        let error = ManyResults::new(requested, outcomes)
            .try_collect_with_cleanup(requested, |_, handle| {
                closed.push(*handle);
                Ok(())
            })
            .unwrap_err();
        let expected: Vec<_> = (0..requested).filter(|index| *index != failed).collect();
        prop_assert_eq!(error.index(), Some(failed));
        prop_assert_eq!(closed, expected);
    }
}

#[test]
fn short_failure_reports_do_not_reserve_the_declared_request_count() {
    let error = ManyResults::new(
        usize::MAX,
        vec![
            Ok(10u8),
            Err(std::io::Error::from_raw_os_error(libc::EACCES)),
        ],
    )
    .try_collect()
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().raw_os_error(), Some(libc::EACCES));
}

#[test]
fn short_owned_reports_clean_every_value_without_reserving_the_missing_suffix() {
    let mut closed = Vec::new();
    let error = ManyResults::new(usize::MAX, vec![Ok(10u8), Ok(20u8)])
        .try_collect_with_cleanup(usize::MAX, |index, value| {
            closed.push((index, *value));
            Ok(())
        })
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(closed, [(0, 10), (1, 20)]);
}
