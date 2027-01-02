# Changes

## [3.2.0] - 2027-01-01

* Fix data race in `set_backtrace_start()` and `set_backtrace_start_alt()`.
  The first `set_backtrace_start()` call now takes effect, and every distinct
  alternative start location is kept

* Add `BacktraceRaw::skip_signal_handler()` for backtraces captured in a signal
  handler

## [3.1.0] - 2026-10-16

* Add BacktraceRaw::from_ips() for stacks walked outside of the backtrace crate

## [3.0.0] - 2026-10-01

* Re-export FailureDiagnostic

* ErrorMessageChained accessors match ErrorMessage: rename msg() to as_bstr(), add
  empty(), from_static(), is_empty(), as_str(), into_string() and with_source()

* Add BacktraceRaw::with_filename_unsynchronized() for signal handlers

* Fix module_path_fs() returning cached module_path() result for the same file

* Fix module_path() for files in a Windows drive root, e.g. `C:\c.rs`

* Fix IntoFailure::fail() for Error<E> double wrapping the error and losing extension items and backtrace

* Capture caller location in ErrorMapping::into_error(), consistent with Error::new()

* Implement Retryable for Error<E>

* ErrorMessageChained is Send + Sync, sources must be Send + Sync

* Rename Error::set_tag(), set_service(), insert_item() to with_tag(), with_service(), with_item()

* Implement ErrorDiagnostic for Failure

* ResultType no longer implements std::error::Error and ErrorDiagnostic, signature() is an inherent method

* ResultType::as_str() takes self by value

* Error::debug() prints tag before service

* Remove deprecated ErrorInfo type alias and ErrorDiagnostic::typ()

## [2.6.0] - 2026-09-07

* Introduce IntoFailure trait

* Rename ErrorInfo to Failure

## [2.5.0] - 2026-08-24

* Add Error::map_err() and Error::from_err() heleprs

## [2.4.0] - 2026-08-10

* Add Backtrace::with_filename() ctor

## [2.3.0] - 2026-06-15

* Export BacktraceRaw type

## [2.2.0] - 2026-04-08

* Add fmt_diag_typ helper

## [2.1.0] - 2026-04-05

* Simplify ErrorDiagnostic trait, remove explicit ResultType category

## [2.0.0] - 2026-04-02

* Remove ResultKind trait

* Move .tp() and .signature() to ErrorDiagnostic

## [1.7.1] - 2026-04-01

* Add ResultType impl for Result<T, E> where E: ErrorDiagnostic

## [1.7.0] - 2026-03-26

* Add support for a user-defined tag to the `ErrorDiagnostic` trait

## [1.6.0] - 2026-03-23

* Rename ResultKind::signature() to ResultKind::category()

## [1.5.2] - 2026-03-20

* Add utility for module path generation

## [1.5.1] - 2026-03-19

* Add BacktraceResolver

## [1.5.0] - 2026-03-19

* Delay backtrace resolve operation

## [1.4.0] - 2026-03-17

* Fix Error::source()

* Tune error formatter

## [1.3.0] - 2026-03-15

* Add error extensions api, get_item() and insert_item() methods

## [1.2.0] - 2026-03-14

* Refactor ErrorDiagnostic trait

* Create ErrorInformation from Error reference

## [1.1.0] - 2026-03-09

* Introduce ErrorInformation type

## [1.0.1] - 2026-03-08

* Allow to create Backtrace

## [1.0.0] - 2026-03-07

* Initial error management implementation
