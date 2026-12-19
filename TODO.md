## todo

### Highest-priority

1. **Encrypted-track detection and decryption are too broad and incomplete**: [`src/main.rs:269–294`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L269-L294), [`src/common/crypto.rs:29–35`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/common/crypto.rs#L29-L35)
   - The check examines only the first segment of the first media part. It can miss encryption introduced by later segments or key rotations.
   - If any selected track is detected as CENC/SAMPLE-AES and a key is supplied, the loop sends **every** downloaded output to the external decryptor, including tracks that may be clear or use a different method.
   - If encryption is detected but no key is supplied, processing continues with the encrypted data; it does not report that decryption was skipped.
   - `decrypt_segment` intentionally passes these methods through unchanged, so `main.rs` is the point that must reliably coordinate decryption.
   - **Files to address:** `src/main.rs`, `src/common/entity.rs` (carry per-output encryption metadata if needed), `src/common/crypto.rs`, and `src/muxer/decryptor.rs`.

2. **Custom HLS method options don’t match their documented behavior**: [`src/main.rs:137–147`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L137-L147), [`src/parser/hls.rs:269–285`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/hls.rs#L269-L285), [`src/common/crypto.rs:12–35`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/common/crypto.rs#L12-L35)
   - The CLI documents `NONE`, but `initial_custom_encrypt` falls back to AES-128 for unrecognized values, including `NONE`.
   - The parser maps `CHACHA20` to `EncryptMethod::Chacha20`, but `decrypt_segment` has no implementation for that method and returns an unsupported-method error.
   - **Files to address:** `src/parser/hls.rs`, `src/common/crypto.rs`, and the CLI docs/validation in `src/main.rs`.

3. **Output suffixes use manifest-controlled values without sanitizing them**: [`src/main.rs:357–367`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L357-L367)
   - Resolution, language, and other suffix values are inserted directly into output paths. Treat them as untrusted filename components: sanitize them before joining with `save_dir`.
   - The resolution suffix also omits the track index. Two selected tracks with the same resolution can collide and overwrite the same output file.
   - **Files to address:** `src/main.rs`; consider sharing a path-component sanitization helper from `src/common/util.rs`.

4. **`--del-after-done` can delete the entire user-specified temp directory**: [`src/main.rs:246–250`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L246-L250), [`src/main.rs:350–352`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L350-L352)
   - When `--tmp-dir` is supplied, cleanup recursively removes that path, not just files created for this run. Cleanup should be restricted to a dedicated application-created child directory or otherwise require a safe ownership check.
   - **Files to address:** `src/main.rs`, possibly `src/downloader/manager.rs` if temp layout is moved there.

5. **The advertised speed limit does not strictly limit transfer speed**: [`src/main.rs:580–591`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L580-L591), [`src/downloader/manager.rs:48–88`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/downloader/manager.rs#L48-L88), [`src/downloader/manager.rs:357–374`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/downloader/manager.rs#L357-L374)
   - The limiter is applied **after the full segment has been downloaded**, so it delays progress after network traffic has already arrived rather than pacing the transfer.
   - Invalid speed values are silently turned into `None`; very low configured limits are raised to at least 1 KiB/s by `SpeedLimiter::new`.
   - **Files to address:** `src/main.rs` for validation/reporting and `src/downloader/manager.rs` to apply rate control while reading the response body.

### Other concrete issues

- **Live segment failures ignore `skip_merge_error`**: [`src/downloader/manager.rs:317–338`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/downloader/manager.rs#L317-L338). Live recording always logs and continues after segment errors, even though the option’s documentation says errors should be skipped only when enabled. Decide whether live failures should be fatal when the flag is false and apply the same policy consistently.
- **Stale downloaded segments can be reused for a different source**: [`src/downloader/manager.rs:146–151`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/downloader/manager.rs#L146-L151), [`src/downloader/manager.rs:222–245`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/downloader/manager.rs#L222-L245). Existing non-empty files are trusted based on a track/segment index-derived path, without checking that they belong to the current manifest. This can produce mixed or incorrect output when temp files persist across runs.
- **Automatic selection omits closed captions**: [`src/main.rs:485–503`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/main.rs#L485-L503). The table recognizes `ClosedCaptions`, but auto/filter selection only considers video, audio, and subtitles.
- **HLS implicit byte-range offsets can carry across unrelated resources**: [`src/parser/hls.rs:147–148`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/hls.rs#L147-L148), [`src/parser/hls.rs:200–217`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/hls.rs#L200-L217). The parser tracks the previous range end but not the resource URI it applies to. Implicit offsets should be scoped to consecutive ranges of the same resource.
- **DASH and MSS negative repeat counts are not expanded**: [`src/parser/dash.rs:671–705`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/dash.rs#L671-L705), [`src/parser/mss.rs:254–283`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/mss.rs#L254-L283). Negative repeat values are reduced to one segment. For manifests that use a negative repeat to mean “repeat until a later timeline boundary/duration,” the resulting playlist will be incomplete.
- **Live DASH duration templates can produce only one segment**: [`src/parser/dash.rs:706–731`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/src/parser/dash.rs#L706-L731). With no known duration, the fallback count is one. This needs explicit handling for dynamic MPDs and their available segment window.

### Related tests and verification gaps

[`tests/parser_tests.rs`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/tests/parser_tests.rs) and [`tests/crypto_tests.rs`](https://github.com/ddCeka/m3u8dl/blob/94ae643d113953c7d6fbc1555d4a37a3683473db/tests/crypto_tests.rs) cover basic HLS/DASH/MSS parsing and inline AES decryption, but not the cases above: mixed clear/encrypted tracks, key rotation, duplicate output suffixes, custom temp cleanup, live error policy, stale temp reuse, implicit byte ranges across URI changes, or negative timeline repeats.
