# Bundled fonts

Self-hosted under the SIL Open Font License 1.1. No runtime fetch (plan.md §1.3).

| File | Family | Weights | Upstream |
|---|---|---|---|
| `InstrumentSans-{400,500,600,700}.ttf` | Instrument Sans | 400 / 500 / 600 / 700 | google/fonts `ofl/instrumentsans` (variable instanced with fonttools) |
| `Newsreader-{400,500}.ttf` | Newsreader | 400 / 500 | google/fonts `ofl/newsreader` (variable instanced, `opsz=16`) |
| `DMMono-{Regular,Medium}.ttf` | DM Mono | 400 / 500 | google/fonts `ofl/dmmono` |
| `IBMPlexSans-{Regular,Medium,SemiBold}.ttf` | IBM Plex Sans | 400 / 500 / 600 | IBM/plex, as bundled by the Blackbird app (Blackbird theme, E22.4) |
| `IBMPlexMono-{Regular,Medium}.ttf` | IBM Plex Mono | 400 / 500 | IBM/plex, as bundled by the Blackbird app (Blackbird theme, E22.4) |
| `XcaliburInter-{Regular,Medium,SemiBold}.ttf` | Xcalibur Inter | 440 / 530 / 600 | rsms/inter, as cut by the xcalibur suite's kit (`make-opencode-fonts.py`; Xcalibur theme, E27) |
| `XcaliburOpenMono-Regular.ttf` | Xcalibur OpenMono | 400 | OpenMono 1.001 (Anomaly, on Iosevka), as subset by the xcalibur suite's kit (Xcalibur theme, E27) |

All are OFL-1.1. Each family's licence and copyright notice is in this directory and ships with the
app. IBM Plex's notice includes the Reserved Font Name "Plex".
