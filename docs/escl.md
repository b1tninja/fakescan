# eSCL (AirScan) device

The same simulated scanner that answers WS-Scan on `/ScannerService` also answers eSCL on
`/eSCL/*`, on the same port and listen address (`--listen 127.0.0.1:3920` keeps it on loopback).
Plain HTTP only; no TLS, no mDNS / DNS-SD announcement: point a client at the URL by hand.
Every device of a multi-device server has its own eSCL root under `/d/{id}/eSCL/`; the default
device also answers on `/eSCL/`. The routes are on whenever the scan service is (`--no-wsd` turns
both off).

This file maps fakescan's model onto eSCL. It is not a protocol description.

## Endpoints

| Method | Path | Answer |
|--------|------|--------|
| `GET` | `/eSCL/ScannerCapabilities` | `200 text/xml`, built from the active profile |
| `GET` | `/eSCL/ScannerStatus` | `200 text/xml`: `State`, `AdfState` (feeder profiles), one `JobInfo` per job (newest first, last 16) |
| `POST` | `/eSCL/ScanJobs` | `201` + absolute `Location: http://{Host}{mount}/eSCL/ScanJobs/{uuid}`; `400` not a `ScanSettings`; `409` settings or device state; `503` + `Retry-After: 1` busy; `500` device down |
| `GET` | `{job}/NextDocument` | `200` one image (`Content-Type` from the format, `Content-Length` always); `404` no more images; `503` + `Retry-After` busy (retry the same request); `409` / `500` the job was aborted |
| `DELETE` | `{job}` | `200` (cancels an open job: `JobCanceledByUser`); `404` unknown job |

An eSCL job is a normal fakescan job: `ScanSettings` become a scan ticket for the same job machine
WS-Scan uses, so `/v1/pages`, patterns, effects, loopback pages, `slow` / `bps`, `/v1/jobs`,
`/v1/tickets` (operation `eSCL ScanJobs`) and `/v1/activity` (kind `escl`) all apply unchanged.

## Capabilities from the profile

| Profile | eSCL |
|---------|------|
| `sources` has `glass` | `Platen` / `PlatenInputCaps`, max 2550 x 3510 (1/300 in) |
| `sources` has `feeder` | `Adf` / `AdfSimplexInputCaps`; max from `feeder.media_sizes` (else 2550 x 4200) |
| `feeder.duplex` | `AdfDuplexInputCaps` + `AdfOption` `Duplex` |
| `feeder.capacity` | `FeederCapacity` |
| `dpi` | `DiscreteResolution` list (X = Y) |
| `colors` (empty = all) | `ColorMode`: `RGB24`, `Grayscale8`, `BlackAndWhite1` |
| `formats` | `jfif`/`exif` -> `image/jpeg`, `png` -> `image/png`, `tiff-single-*` -> `image/tiff`, `pdf-a` -> `application/pdf`; `dib`, `xps`, `jpeg2k`, `tiff-multi-*` are not offered |
| `optical` (else max dpi) | `MaxOpticalXResolution` / `MaxOpticalYResolution` |

`ScanSettings`: `InputSource` `Platen` (default) or `Feeder` (+ `Duplex` true -> `ADFDuplex`),
`DocumentFormatExt` (else `DocumentFormat`; default the first offered), `ColorMode`,
`XResolution` / `YResolution` (must be equal), `ScanRegions` in `ThreeHundredthsOfInches`
(converted to 1/1000 in and validated like a WS-Scan region, with the request's own `MustHonor`).
Everything else the client chose is checked strictly: a value the profile lacks is a `409`,
never a substitution. A platen job is one image; a feeder job takes the whole loaded stack (one
image per sheet, two for duplex) and `NextDocument` answers `404` when the tray is done. A
`pdf-a` job delivers all its pages in one document.

## States and faults

`ScannerStatus` `State`: `Down` (offline, internal error), `Stopped` (jam, cover open, multi
feed, interlock, storage full, lamp error), `Testing` (calibrating), `Processing` (an open job,
busy, temporary error), else `Idle`.

`AdfState`, first match: `ScannerAdfJam` (jam), `ScannerAdfMultipickDetected` (multi feed),
`ScannerAdfHatchOpen` (cover open), `ScannerAdfProcessing` (feeder job open), `ScannerAdfLoaded`
(feeder ready: sheets loaded, sticky FEED_READY, or the `empty_feeder_brother` emulation),
else `ScannerAdfEmpty`.

| fakescan fault | `POST ScanJobs` | `NextDocument` | `JobInfo` afterwards |
|----------------|-----------------|----------------|----------------------|
| feeder empty (no sheets, Feeder source) | `409` | - | - |
| `empty` plan kind / `empty_mid_job` | - | `404` (job ends early) | `Completed`, `JobCompletedWithErrors` |
| `jam` (sticky, `jam_after_n`, plan) | `409` | `409`, job aborted | `Aborted`, `AbortedBySystem` |
| `cover_open`, `interlock_open`, `storage_full`, `lamp_error` | `409` | `409`, job aborted | `Aborted`, `AbortedBySystem` |
| `multi_feed` (double feed) | `409` | `409`, job aborted | `Aborted`, `AbortedBySystem` |
| `busy` (sticky flag) | `503` | `503` until cleared | `Processing` |
| `busy` plan kind (one refusal) | - | `503` once, the retry gets the page | `Processing` |
| `temporary` | `503` | `503` | `Processing` |
| `offline`, `internal` | `500` | `500`, job aborted | `Aborted`, `AbortedBySystem` |
| `cancel` plan kind (panel cancel) | - | `404` | `Canceled`, `JobCanceledAtDevice` |
| client `DELETE` of an open job | - | `404` | `Canceled`, `JobCanceledByUser` |
| `abort` plan kind | - | `200` with the full `Content-Length`, body cut, connection reset; the page is not counted, the next `NextDocument` sends it again | `Processing` |
| `abort_retrieve*` (legacy) | - | the same cut, but the page counts as delivered (as on WS-Scan) | `Processing` |
| idle timeout (`FAKESCAN_JOB_TIMEOUT_SECS`) | - | `404` | `Aborted`, `AbortedBySystem` |
| `empty_feeder_brother` | `503` after `empty_feeder_delay_ms` | - | - |

An aborted or cancelled job puts the sheets it never fed back on the tray, the same as a WS-Scan
cancel. A sticky condition stays raised (and in `ScannerStatus`) until `/v1/fault` clears it or
`/v1/reset`.

The `cancel` fault-plan kind (aliases `cancel_at_device`, `panel_cancel`) is shared with WS-Scan:
there the next `RetrieveImage` faults `wscn:ClientErrorJobCancelled` and the job is in
`GetJobHistory` as `Canceled` / `JobCanceledAtDevice`. `"when": "now"` with no job running waits
for the next job.

## Example

```bash
fakescan --profiles profiles --profile brother-wsd --listen 127.0.0.1:3920
curl -s -X POST http://127.0.0.1:3920/v1/pages -H "content-type: application/json" -d '{"count":2}'
curl -s http://127.0.0.1:3920/eSCL/ScannerCapabilities
curl -si -X POST http://127.0.0.1:3920/eSCL/ScanJobs -H "content-type: text/xml" --data-binary @settings.xml
curl -s -o page1.jpg http://127.0.0.1:3920/eSCL/ScanJobs/<uuid>/NextDocument
```

Tests: `crates/fakescan/tests/escl_flow.rs`.
