# EC Extension: OpenFX (`ec-extension-ofx`)

> [!WARNING]
> **Unofficial.** This is not part of [EffectCraft](https://github.com/storytold/effectcraft) and
> isn't supported by its maintainers or by any plug-in vendor. Please report problems in
> [this repository's Issues](https://github.com/glumbis/ec-extension-ofx/issues).

Run **OpenFX (OFX) plug-ins** in [EffectCraft](https://github.com/storytold/effectcraft) as
ordinary effects: Boris FX **Continuum** and **Sapphire**, Red Giant **Universe**, RE:Vision
**Twixtor**, the free OFX collections and other plug-ins with a CPU render path. They show up in Effects &
Presets, their settings appear in Effect Controls, and they take keyframes and expressions.

This is an **external effect helper**: a small program, `effectcraft-helper-ofx`, that EffectCraft
starts next to itself. The plug-ins run inside the helper, never inside EffectCraft. **If a plug-in
crashes, EffectCraft keeps running**: it shows ⚠ on the effect, leaves the frame as it was and
starts the helper again for the next frame.

```
EffectCraft ──(pipe: small JSON messages)──▶ effectcraft-helper-ofx ──▶ your .ofx plug-ins
      ▲                                              │
      └──────(shared frame file: the pixels)─────────┘
```

Tested on **Windows 11** (RTX 3060 6 GB, 16 GB RAM) with EffectCraft's own commands: each effect
applied to a clip and a frame rendered, each preset applied and rendered. **macOS and Linux were not
tested with real plug-ins**; CI builds and runs the test plug-in there.

| Plug-in (OFX) | Version | Effects loaded and rendered | Presets listed | Presets rendered |
|---|---|---|---|---|
| Boris FX Continuum | 2027 (20.0.2) | 425 / 425 | 15,965 | 15,965 |
| Boris FX Sapphire | 2027 (20.0) | 293 / 293 | 4,139 | 4,139 |
| Red Giant Universe | 2027.0 | 106 / 106 | 1,960 | 1,960 |
| Red Giant Magic Bullet, Trapcode, VFX | 2027 | 10 / 10 | — | — |
| RE:Vision Twixtor | 5.5.1 (OFX) | 3 / 3 | — | — |
| Topaz Video | 1.8.0 | 4 / 4 | — | — |
| Dehancer Pro | 7.5.1 | 1 / 1 (one effect; film profiles, grain, halation, bloom and the rest are its settings) | — | — |
| Boris FX Mocha Pro | 2026.5.1 | 1 / 1 (one effect; tracking, removal and the rest open in Mocha's own window) | — | — |
| Boris FX Silhouette | 2026 | 1 / 1 (one effect that holds a Silhouette node tree; 157 non-ML nodes rendered, below) | — | — |
| `ec-test-ofx` (in this repo) | — | tested in CI on Windows, Linux and macOS | — | — |

Red Giant (Universe, Trapcode, VFX) and Dehancer list their effects only for host names they know;
they were tested with an entry in `ofx_host_names_by_plugin.txt` (see [Using it](#using-it)).
13 effects render a blank frame on their own because they need a second clip or a reference frame
(Sapphire compositing and FlickerMatch, cut transitions); set those inputs as in other hosts.
All 22,064 presets apply and render with no errors. As in other hosts, some start out black until
they are set up: compositing, blend and transition presets need their second clip picked, Face ML
presets need a face in the shot, and some mask presets output only the matte.
Presets: `.bsp`, `.xml`, `.gp` and `.rgx` files are read by the helper (EffectCraft reads no
plug-in preset format) and listed under Effects & Presets ▸ Animation Presets ▸ Plug-in Presets.

Silhouette's tools (its nodes, ML and non-ML) live inside the one Silhouette effect and can be driven by
Silhouette's own Python scripting once the user allows scripting in Silhouette. 157 non-ML nodes, each
in a saved Silhouette project, render through the helper, and render the same on every helper version tested.

First start, on the same machine, from an empty config and an emptied file cache: pressing **Search for
OFX Plug-ins** loads all 849 effects and 22,064 presets in about 40 s.

A 4K export (3840×2160, 80 frames, a Continuum Particle Illusion preset), 2 rounds each, pixels identical across every build:

| EffectCraft build | 8-bit time/frame | 32-bit time/frame | EffectCraft memory peak |
|---|---|---|---|
| plug-in presets branch only | 0.46 s | 0.57 s | 7.7 GB |
| + GPU upload fix | 0.38 s | 0.51 s | 7.9 GB |
| + export cache cap | 0.44 s | 0.55 s | 2.0 GB |
| + all three fixes | 0.38 s | 0.50 s | 1.9 GB |

With the GPU upload fix the 8-bit export matches After Effects rendering the same preset at 8-bit
on this machine: about 0.39 s per frame.

## What you need

- EffectCraft with **external effect helper** support (in [storytold/effectcraft](https://github.com/storytold/effectcraft)
  since November 2026). Plug-in presets, push buttons and Search for OFX Plug-ins also need
  [storytold/effectcraft#5157](https://github.com/storytold/effectcraft/pull/5157); until it is merged, build EffectCraft from
  [khuxx/effectcraft `push/new`](https://github.com/khuxx/effectcraft/tree/push/new). With EffectCraft 0.26
  this helper shows only plug-ins it has already cached; keep the earlier helper release for 0.26.
- The **OFX** versions of your plug-ins, installed with their own installers.

## Install

1. **Get the helper.** Download `effectcraft-helper-ofx` for your system from
   [Releases](https://github.com/glumbis/ec-extension-ofx/releases) (or the artifacts of the latest
   [CI run](https://github.com/glumbis/ec-extension-ofx/actions)), and check it against
   `SHA256SUMS.txt`. Or build it yourself (below).
2. **Put it where EffectCraft looks**, any one of:
   - a `helpers` folder next to the EffectCraft program (`effectcraft.exe`);
   - `helpers` in EffectCraft's settings folder: `%APPDATA%\EffectCraft\helpers` (Windows),
     `~/Library/Application Support/EffectCraft/helpers` (macOS), `~/.config/effectcraft/helpers`
     (Linux);
   - any folder you list in the `EFFECTCRAFT_HELPER_PATH` environment variable.
3. **Install your plug-ins' OFX versions.** They go to the standard OFX folder, where the helper
   finds them:

   | OS | Standard folder |
   |---|---|
   | Windows | `C:\Program Files\Common Files\OFX\Plugins` |
   | macOS | `/Library/OFX/Plugins` |
   | Linux | `/usr/OFX/Plugins` |

   Other folders: list them in `OFX_PLUGIN_PATH`, or use **Effect ▸ Load Plug-ins Through Helper…**.
4. **Start EffectCraft.** It starts the helper, which scans the plug-ins; large suites take a few
   seconds. The effects appear in **Effects & Presets** under their own categories.

Check it's working: `effectcraft-helper-ofx --list` prints every effect the helper finds, and
the control command `effect.helpers.list` shows whether EffectCraft started it.

## Using it

- Apply OFX effects like any other effect. Their ids are the OFX identifiers, lower-cased
  (projects made with the earlier in-process fork build keep working).
- **Effect ▸ Scan for Effect Helpers** starts the helper again if you installed it while
  EffectCraft was running.
- **Effect ▸ Load Plug-ins Through Helper…** loads a plug-in folder outside the standard
  locations.
- If something goes wrong, hover the ⚠ next to the effect name in Effect Controls. An effect
  that crashes the helper 3 times is turned off; `effect.helpers.scan {"retry": true}` turns it
  back on. To start EffectCraft without any helper, set `EFFECTCRAFT_NO_HELPERS=1`.
- Plug-in trials render a watermark until you activate them with the vendor's tools.
- Some plug-ins offer nothing to a host they don't know. The helper always calls itself
  `EffectCraft`; it never picks another host's name on its own. To give such plug-ins a host name
  they accept, list them in `ofx_host_names_by_plugin.txt` in EffectCraft's settings folder (beside
  the effect cache), one `key = host name` per line, `#` for comments, then press **Search for OFX
  Plug-ins**. A key is the start of a plug-in identifier or of the plug-in file's folder:
  ```
  com.redgiant = YourHostName
  C:\Program Files\Common Files\OFX\Plugins\DehancerPro = YourHostName
  ```
  Use a folder for plug-ins that check the host before they list their effects (Dehancer). Set
  only a name your plug-in licence allows. `EFFECTCRAFT_OFX_HOST_NAMES` (`key=name;key=name`)
  does the same and comes first; `EFFECTCRAFT_OFX_HOST_NAME` sets one name for every plug-in.

Tips for RSMB, Twixtor and Sapphire, how OFX parameters and contexts map onto EffectCraft, and
what isn't supported: **[docs/GUIDE.md](docs/GUIDE.md)**.

## Build it yourself

You need [Rust](https://rustup.rs/) 1.95 or newer (on Windows, the Visual Studio C++ build
tools).

```sh
git clone https://github.com/glumbis/ec-extension-ofx
cd ec-extension-ofx
cargo build --release
# → target/release/effectcraft-helper-ofx (.exe on Windows)
./target/release/effectcraft-helper-ofx --list
```

Release zips with checksums: `./package.sh` (or `pwsh package.ps1` on Windows) → `dist/`.

Tests, including an end-to-end run through the real helper with the bundled test plug-in:
[docs/GUIDE.md § Testing the host](docs/GUIDE.md#testing-the-host).

## How it's put together

| Path | What |
|---|---|
| `src/main.rs` | The helper program: loads OFX plug-ins and serves them with `effectcraft_helper_host::serve` |
| `ofx-host/` | `effectcraft-ofx`, the OpenFX 1.4 host (property, parameter, image effect, memory, multithread, message, progress, timeline suites; clips; the crash-on-load blocklist) |
| `test-plugin/` | `ec-test-ofx`, a tiny dependency-free OFX plug-in used by the tests |
| `tests/through_helper.rs` | End to end: EffectCraft's helper host ⇄ this helper ⇄ the test plug-in, including a killed helper |

The protocol is EffectCraft's
[external effect helper protocol](https://github.com/glumbis/effectcraft/blob/claude/openfx-external-helper-jdpn38/docs/external-helpers.md),
and the reasons for the design are in its
[ADR](https://github.com/glumbis/effectcraft/blob/claude/openfx-external-helper-jdpn38/docs/adr/0001-external-effect-helpers.md).
Any program that speaks it can be a helper; this one is written in Rust and reuses EffectCraft's
plug-in types.

## Related

- [EffectCraft](https://github.com/storytold/effectcraft): the official project.
- [glumbis/effectcraft](https://github.com/glumbis/effectcraft): the unofficial fork with an
  all-in-one Windows download (OpenFX built in, plus `.aep` import).
- [OpenFX](https://github.com/AcademySoftwareFoundation/openfx) · [docs](https://openfx.readthedocs.io).

## License

MIT OR Apache-2.0. See [ATTRIBUTION.md](ATTRIBUTION.md) for the OpenFX headers (BSD-3-Clause).
Built by [@glumbis](https://github.com/glumbis), mostly written with Claude Code.
