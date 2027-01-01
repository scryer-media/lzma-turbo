# Unsafe-code validation

`unsafe` is allowed where the C relies on the margin invariant (see the
fast-loop invariants in `docs/porting.md`), and elsewhere only with the
verification recorded here.
Every unsafe block carries a `// SAFETY:` comment identifying its invariant
and the check that establishes it. Portable encoder paths have checked
differential tests in the ordinary native suite and the required
`unchecked-kernel-miri` CI job. Miri results do not verify assembly or OS FFI.

Each entry names the unsafe surface, the tests that check it, and whether
Miri, the native suite or both run them. A change to an unsafe surface
updates its entry in the same commit; a new surface lands with one.

## Inventory

- On wasm32, with SIMD128 or without, the binary-tree walk compares matches
  with `straddling_run` in `src/enc/match_run.rs`. It reads two unaligned
  words only while both fit in the published window. The reported length
  is capped at the match limit even when a word straddles it.
  `the_tree_scan_clamps_words_at_each_match_and_window_boundary` checks
  the word loads and tails natively and in Wasmtime. Its `the_` prefix
  also selects it for the `unchecked-kernel-miri` CI job. In
  the SIMD128 `repeat_matches`, two vector stores fill eight checked links for
  distance one and three fill twelve checked output words for each full
  batch. Wasmtime runs
  `long_match_batches_preserve_tree_links_and_output_limits` against the
  indexed walk, including partial batches, overlaps and output limits.
  Miri does not execute the Wasm vector stores.
- Wasm SIMD128 `arm64_simd` processes four complete ARM64 instructions
  per 16-byte chunk. Both unaligned accesses stay within the chunk.
  The Wasmtime test
  `arm64_groups_match_scalar_on_every_opcode_and_page_boundary` compares
  both directions with the scalar loop for every high 12-bit pattern at
  page boundaries and PC wrap, including unaligned input and tails.
  These Wasm instructions run outside Miri.
- Wasm SIMD128 short-distance copies in `lzma_dec_decode_real` use the
  previous 16 bytes only after the dictionary cursor and pre-match stream
  position both reach 16. Each store consumes 16 of the remaining output
  bytes and leaves a scalar tail. The Wasmtime run of
  `short_match_periods_cross_dictionary_and_output_boundaries` checks
  periods 1 through 17 at dictionary wraps and short caller output limits.
  The native run checks the portable path. The Wasm instructions are
  exercised on Wasmtime and in Chromium, outside Miri.
- On wasm32, `lzma_dec_decode_real` copies matches of eight bytes or more with
  `copy_match`, which loads and stores unaligned words and ends with one that
  may overlap the last. It is used only when the source did not wrap, so that
  every word loaded was final before the word it is stored to.
  `a_word_match_copy_is_the_byte_copy_and_writes_nothing_else` in
  `src/lzma/decode.rs` compares it with the byte loop at distances 1 to 40 and
  above, with the bytes around the match, natively and on Wasmtime. The
  Wasmtime runs of
  `match_distances_near_the_dictionary_size_cross_its_end` and
  `short_match_periods_cross_dictionary_and_output_boundaries` check the
  condition at the dictionary's end.
- Tree/table pointer access and the portable register walk:
  `the_unchecked_walk_is_the_checked_walk_on_any_tables`,
  `the_walk_refuses_what_it_cannot_vouch_for`, and the six
  `the_register_walk_*` tests in `src/enc/lz_find_mt.rs`. Native and Miri;
  Miri exercises the portable walk and its entry-margin wrapper, including
  unaligned whole-node copies and repeated nodes at each output boundary.
  ARM64 builds with `asm` for a system other than macOS or Linux select
  this portable walk; it is Rust pointer code, covered by both native
  differential tests and Miri.
- x86-64 assembly kernels: native-only. The fixed `asm` candidate selects
  `sdk_walk_faithful` in `src/enc/bt_kernel_x86_64_sdk.S`, the complete
  upstream expansion. The six
  `the_register_walk_*` tests also invoke it directly and compare answers,
  mutated trees and output against the checked walk, including invalid
  margins, short output, SDK modes/error order, and every word/tail.
  The earlier `sdk_walk` in `src/enc/bt_kernel_x86_64.S` remains available
  to native tests and the non-default `kernel-ab` feature.
  `sdk_walk_faithful_wide` in
  `src/enc/bt_kernel_x86_64_sdk_wide.S` retains that flow with the bounded
  match extension, also only for tests and `kernel-ab`. All six tests
  explicitly run all three variants through the same margin wrapper; no
  environment mutation is needed to select a test variant. Miri never
  executes assembly. Branch targets inside these files are `L`-prefixed:
  on Mach-O only `L` is assembler-local, and a `.L` label is a symbol that
  starts its own atom, which `-dead_strip` removes when nothing references
  it, so the fall-through code behind it vanishes from a release build.
  The Rosetta CI lane runs these walks in an x86-64 macOS release build.
- macOS and Linux ARM64 `sdk_walk_arm64` in `src/enc/bt_kernel_aarch64_sdk.S`:
  diagnostic-only complete SDK instruction flow. The six native
  `the_register_walk_*` tests explicitly run it through the same checked
  margin wrapper and compare output, tree mutations and error ordering.
  `sdk_walk_arm64_wide` in `bt_kernel_aarch64_sdk_wide.S` carries the
  portable bounded word scan and early child fetch into that flow. All six
  tests explicitly exercise these assembly variants and pass on ARM64.
  `sdk_walk_arm64_negative` in `bt_kernel_aarch64_negative.S` ports the
  upstream x86 negative-offset control flow, child-first mismatch path
  and long-copy loop to ARM64 with bounded word reads. The same six native
  tests cover its output, tree mutations, tails and refusal ordering.
  macOS and Linux ARM64 builds with `asm` select the negative-offset port;
  Miri excludes this assembly and cannot verify it.
- Darwin anonymous output mappings in `src/enc/mapped_output.rs`:
  `mapped_output_is_zeroed_bounded_and_owned_across_threads` checks native
  mapping initialization, rejected sizes, independent lifetimes and Send.
  `mapped_output_matches_owned_blocks_and_preserves_pending_storage`
  checks encoder byte parity, pending-buffer isolation, reuse and write
  errors. This OS FFI is native-only; Miri retains the Vec-backed path.
  Only opted-in streamed byte sinks use mappings; custom ownership sinks
  retain their existing Vec delivery. Mappings never become public Vecs.
- Shared decoder/encoder `zeroed_vec` in `src/buffer.rs`:
  `a_zeroed_vec_is_zeroes_of_every_zeroable_type` beside it exercises the
  common allocator in every feature set, native and Miri. `decoder_dictionary_allocation_failure_is_recoverable` checks both
  decoder constructors under allocation refusal natively. Huge-page advice
  remains encoder-only; the decoder allocation uses only `core` and `alloc`.
- Caller-lent dictionaries in `src/window.rs` and `DicBuf` in
  `src/buffer.rs`: the slice views over a `WindowMemory`'s pointer and the
  `Send`/`Sync` impls of `CallerWindow`. The `window::tests::` cases decode
  raw LZMA and LZMA2 on heap windows filled with non-zero garbage and
  compare with owned dictionaries, natively and in the Miri kernel job, and
  check that a length over `isize::MAX`, asked for or returned, is refused
  before any slice is built. `tests/window.rs` does the same for the xz
  readers natively, including the threaded ones, whose workers each decode
  a block on their own lent window and move it back across threads. The
  `window::tests::` cases also decode raw LZMA2 at two threads through
  `Lzma2ParallelDecoder` (`decode` and `decode_at`), `Lzma2ParallelReader`,
  `Lzma2AdaptiveDecoder` and `Lzma2RunDecoder` on garbage-filled windows,
  native and Miri: each worker writes its block or run into a lent window,
  sends it back across threads, and reuses it for its next one, and every
  window is released after success, refusal on any ask, an allocator panic,
  short or longer-than-asked memory, a failing output, a drop mid-decode
  and a damaged stream; the test allocator counts the windows alive at once
  and checks them against `max_windows()` and the per-window bound. The
  cases that decode more than 100 KiB are skipped under Miri. The
  `decode_window` fuzz target compares the same threaded decodes on lent
  and owned memory, and checks every window asked for against the bound
  and the windows alive at once against `max_windows()`. The decode loops receive the same base pointer shape
  as with a `Vec`.
- Dictionaries and probability tables reused through `ReaderMemory`, which
  reach the decode loops holding an earlier stream's contents and may be
  longer than the stream needs: the `reader::reuse_tests::` cases decode on
  buffers filled with non-zero garbage and compare with new ones, and the
  `decode_reused` fuzz target does the same for arbitrary streams. The xz
  decoders keep these buffers between blocks as well:
  `tests/xz_at.rs::a_reader_on_kept_memory_reads_the_same_file` compares them
  with new ones across block sizes, filters and damaged files.
- Shared finder storage and borrowed direct-input lifetime/ownership in
  `run_block`: `a_direct_block_is_read_as_the_copied_window_is` in
  `src/enc/lz_find_mt.rs`, native and Miri; native producer panic,
  cancellation and reuse tests cover the threaded lifecycle as well.
  `a_streamed_window_is_counted_when_reusing_a_block_coder` also checks
  retained-window accounting between streams, natively.
  Shared window references must be constructed directly from the raw base
  through the consumer's published prefix, never over the writable append
  tail. `the_published_window_stays_disjoint_from_hash_append` holds the
  real window accessor across a synchronized `read_block` short read and
  EOF. The other `the_published_window_*` tests cover physical clamping,
  history, stored chunks, reuse and parked fallback state. These new tests
  are selected by the native and Miri kernel CI filters, and the
  `unchecked-kernel-miri` job runs each one under Miri. Native passes alone
  do not prove this reference invariant; the Miri run is what does.
  The safe owned-input transfer into the single-threaded finder is covered
  by `owned_blocks_match_copied_windows_and_return_their_allocation` in
  `src/enc/lzma2_enc.rs`, natively and under Miri, including write errors
  and reuse through both owned and copied windows.
- macOS `release_large` in `src/buffer.rs` consumes a large byte Vec and
  advises only complete pages inside that allocation with `MADV_FREE` before
  deallocation. No advised bytes are read again. The encoder gives it surplus
  block outputs; other slots are untouched.
  `releasing_a_large_buffer_leaves_its_neighbours` covers sizes either side
  of the boundary and buffers with capacity beyond their length.
  `reclaiming_surplus_output_preserves_live_allocations` exercises the
  real FFI and verifies neighboring buffers and delivery natively. Large
  consumed buffers first use `shrink_result` to reduce allocator retention;
  realloc refusal preserves the existing advice/free fallback. Miri
  excludes this OS call; it does not verify allocator reclamation.
- `shrink_result` owns a global-allocator byte vector and only reallocates
  to a nonzero size below its capacity; a null return preserves ownership.
  `shrinking_a_result_preserves_bytes_and_releases_capacity` checks empty,
  full and shortened buffers natively and in the Miri kernel job.
  `result_shrink_failure_preserves_solid_and_parallel_output` injects
  failure in both encoder paths natively.
- The test-only allocator in `tests/encoder_alloc.rs` delegates successful
  allocations, reallocations and deallocations to `System`, and injects
  null returns for selected layouts. Its native tests are
  `hash_chain_head_allocation_failure_is_recoverable`,
  `decoder_dictionary_allocation_failure_is_recoverable`,
  `failed_reconfiguration_keeps_the_allocated_coder_usable`, and the
  result-shrink failure test above; this allocator is not part of the
  library or the Miri kernel job.
- Low-hash/table access in `mix_matches_kind`:
  `the_mix_matches_kernel_matches_checked_tables`, native and Miri.
  The `mix_matches_sdk` position-relative address path, selected by the
  fixed x86-64 `asm` candidate, is also
  covered by `the_sdk_consumer_preserves_checked_streams_and_normalization`
  and `the_sdk_consumer_preserves_checked_held_block_tails`, comparing
  full LZ-owned state and outputs with the checked consumer across all
  finder families, both tail rules, and normalization. Native stream
  coverage explicitly proves window slides; Miri bounds the stream size.
- `HeldRecords`, `consume_matches` and `consume_skip` in
  `src/enc/lz_find_mt.rs`: only real producer acquisition certifies the
  complete record partition. Raw pointers stay in one held block, and
  only numeric positions survive handoff. Output capacity is checked
  independently; short outputs and synthetic state retain the indexed
  fallback. Reset, allocation replacement and teardown revoke provenance.
  `held_records_preserve_short_output_and_synthetic_failure_state` checks
  full fallback state and output; the stream/normalization consumer tests,
  `skip_spans_preserve_checked_streams_and_normalization`, and
  `a_direct_block_is_read_as_the_copied_window_is` compare independent
  indexed consumption through interleavings, slides, cancellation and
  reuse. `the_sdk_fused_consumer_preserves_produced_threaded_tails`
  compares the fused positional BT4 consumer with the checked indexed
  consumer on actual producer records, including short tails, full output
  sentinels and consumer state, natively and under Miri. The
  register-walk tests also check successful record partitions for every
  native backend. `consume_skip` and the indexed path of `skip_kind` share
  one loop, `skip_span`, over either cursor. Native tests do not establish
  Miri verification, and Miri never verifies the assembly producers.
- High-hash table access in `get_heads` / `heads_loop`:
  `get_heads_matches_the_indexed_loop` compares heads and the entire
  mutated table against the indexed oracle for all seven families natively.
  Miri uses bounded 16-bit tables for trusted H2/H3/H4/H5. Big families
  retain full 24-bit trusted-domain native coverage; Miri exercises their
  checked fallback through `get_heads_domain_fallback_preserves_checked_mutations`,
  including arbitrary masks/CRC values, short tables/windows, and mutations
  before a panic. `get_heads_refuses_a_short_window` checks entry rejection.
- `EncodeWindow` byte/word reads and parser `match_word!` / `opt!`
  indexing: `encoder_window_reads_match_the_checked_parser` in
  `src/enc/lzma_enc.rs`, native and Miri, across finder families, parser
  modes, windows and tails. `the_window_match_lengths_equal_the_bytewise_oracle`
  also checks match lengths in the native suite.
- `Finder::*_for` variant assumptions (`unreachable_unchecked`): the same
  checked-parser differential test exercises the single-threaded,
  inline and threaded variants natively and under Miri. `MT` is selected
  at block entry and the finder variant cannot change within the block.
- `madvise_hugepage` and `madvise_nohugepage` in `src/huge_pages.rs`,
  which the encoder's tables and the decoder's dictionary are advised
  through:
  `the_advice_covers_only_whole_huge_pages_inside_the_buffer` checks the
  range, and `the_kernel_takes_the_advice_and_the_bytes_are_unchanged` and
  `the_kernel_withdraws_the_advice_and_the_bytes_are_unchanged` check the
  real FFI calls natively on Linux;
  `a_kept_finder_withdraws_huge_pages_for_a_small_stream` checks the
  mapping flags a kept finder ends with. Miri has no `madvise`.
- SDK normalization kernels in `src/enc/lz_find/normalize.rs`:
  `normalization_matches_scalar_at_every_alignment_and_tail` checks prefix,
  bulk and tail against scalar saturation, including every word alignment.
  `normalization_x86_kernels_match_scalar` directly exercises SSE4.1 and
  AVX2 after runtime feature checks, natively only. Miri selects the scalar
  path and cannot verify the architecture kernels; ARM needs native tests.
- Diagnostic BCJ2 pointer cursors in `src/filters/bcj2/cursor.rs`:
  `sdk_cursor_matches_checked_at_every_stream_and_output_edge` and
  `sdk_cursor_matches_checked_for_malformed_streams` compare output, input
  consumption, error and every decoder-state field, natively and in the
  Miri kernel job. The port is available only to tests and `kernel-ab`;
  default production decoding retains the checked slice implementation.
