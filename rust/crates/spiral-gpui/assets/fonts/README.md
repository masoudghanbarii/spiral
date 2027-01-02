# Bundled design fonts

Inter, Space Grotesk and JetBrains Mono, each under the SIL Open Font License 1.1
(see `OFL-*.txt`). They are registered at startup and in the headless snapshot, so the
app and the gallery never depend on machine-installed fonts.

Each file is one static weight, cut from the upstream variable font with fontTools
(`instancer`; Inter at optical size 14). GPUI's macOS text system ignores a variable
font's axes, so a weight the design uses needs its own file here and in `src/fonts.rs`.
