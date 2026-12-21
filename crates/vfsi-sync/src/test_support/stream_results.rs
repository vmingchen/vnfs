use crate::api::{StreamCompletion, StreamOptions, Vfsi};
use std::{num::NonZeroUsize, ops::ControlFlow};
use vfsi_core::ScalarExt;
use vfsi_core::{FailureState, IoProgress};

/// Shared public contract; the caller owns and removes the fixture directory.
pub fn public_stream_results(fs: &impl Vfsi, directory: &str) {
    let options = StreamOptions::new().with_chunk_size(NonZeroUsize::new(2).unwrap());
    assert!(
        fs.vstream_each(&[] as &[&str], options, |_, _| panic!("empty stream"))
            .unwrap()
            .is_empty()
    );
    if let Err(error) = fs.mkdir(directory) {
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }
    let first = format!("{directory}/first");
    let last = format!("{directory}/last");
    let missing = format!("{directory}/missing");
    fs.write(&first, b"abcdef").unwrap();
    fs.write(&last, b"uvwxyz").unwrap();
    let paths = [&first, &missing, &last];
    let mut bytes = [Vec::new(), Vec::new(), Vec::new()];
    let mut finished = [false; 3];
    let outcomes = fs
        .vstream_each(&paths, options, |index, chunk| {
            assert!(!finished[index]);
            finished[index] = chunk.eof;
            assert_eq!(chunk.offset, bytes[index].len() as u64);
            assert!(chunk.data.len() <= 2);
            // Callbacks must not hold the backend lock.
            fs.capabilities()?;
            bytes[index].extend_from_slice(chunk.data);
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(finished, [true, false, true]);
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].as_ref().unwrap(), &StreamCompletion::Complete);
    assert_eq!(outcomes[2].as_ref().unwrap(), &StreamCompletion::Complete);
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Failed);
    let _: &std::io::Error = error.cause();
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    assert!(error.progress().is_none());
    assert_eq!(bytes, [b"abcdef".to_vec(), vec![], b"uvwxyz".to_vec()]);

    // Rejecting an empty EOF must fail only that input, with no byte progress.
    let empty = format!("{directory}/empty");
    fs.write(&empty, b"").unwrap();
    let mut ends = [0; 2];
    let outcomes = fs
        .vstream_each(&[&empty, &last], options, |index, chunk| {
            if chunk.eof {
                ends[index] += 1;
            }
            if index == 0 {
                assert!(chunk.eof && chunk.data.is_empty());
                assert_eq!(chunk.offset, 0);
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(ends, [1, 1]);
    let error = outcomes[0].as_ref().unwrap_err();
    assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidData);
    assert!(error.progress().is_none());
    assert_eq!(outcomes[1].as_ref().unwrap(), &StreamCompletion::Complete);

    let mut calls = [0; 2];
    let outcomes = fs
        .vstream_each(&[&first, &last], options, |index, chunk| {
            calls[index] += usize::from(!chunk.data.is_empty());
            if index == 0 && chunk.offset == 2 {
                Err(std::io::Error::from_raw_os_error(libc::EACCES))
            } else {
                Ok(ControlFlow::Continue(()))
            }
        })
        .unwrap();
    let error = outcomes[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Failed);
    let _: &std::io::Error = error.cause();
    assert_eq!(
        vfsi_core::internal::errors::to_errno(error.cause()) as u32,
        libc::EACCES as u32
    );
    assert_eq!(
        error.progress(),
        Some(&IoProgress::Stream { next_offset: 2 })
    );
    assert_eq!(outcomes[1].as_ref().unwrap(), &StreamCompletion::Complete);
    assert_eq!(
        calls,
        [2, 3],
        "callback errors isolate files without replay"
    );

    let mut calls = 0;
    let outcomes = fs
        .vstream_each(&paths, options, |index, chunk| {
            calls += 1;
            assert_eq!((index, chunk.offset), (0, 0));
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(
        outcomes[0].as_ref().unwrap(),
        &StreamCompletion::Stopped { next_offset: 2 }
    );
    assert!(outcomes[1].is_err(), "stop retains the known failed OPEN");
    assert_eq!(
        outcomes[2].as_ref().unwrap(),
        &StreamCompletion::Stopped { next_offset: 0 }
    );
    assert_eq!(calls, 1);

    // More than one bounded cohort: an early failure cannot block later waves.
    let paths: Vec<_> = (0..40)
        .map(|index| if index == 1 { &missing } else { &last })
        .collect();
    let mut received = [0; 40];
    let outcomes = fs
        .vstream_each(&paths, options, |index, chunk| {
            assert_eq!(chunk.offset, received[index]);
            received[index] += chunk.data.len() as u64;
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(outcomes.len(), 40);
    for (index, outcome) in outcomes.into_iter().enumerate() {
        if index == 1 {
            assert!(outcome.is_err());
            assert_eq!(received[index], 0);
        } else {
            assert_eq!(outcome.unwrap(), StreamCompletion::Complete);
            assert_eq!(received[index], 6);
        }
    }
}
