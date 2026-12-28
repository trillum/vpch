# vpch

Changes the pitch of your voice live, between any microphone and any output on your PC.

## Download

Download the latest version from [GitHub Releases](https://github.com/trillum/vpch/releases/latest).

1. Download `vpch.exe` from the latest release.
2. Run `vpch.exe`. No installation or additional files are required.

## Run from source

Alternatively, you can build and run it from source:

```powershell
cargo run --release
````

The finished program is `target\release\vpch.exe`. It needs no other files.

1. Pick your microphone, and where to send the changed voice.
2. Press **Start** and speak. Blue is your voice, red is what comes out.
3. Drag the chart up or down, or use the sliders. Double-click a slider to reset it.

| Control | What it does                                                            |
| ------- | ----------------------------------------------------------------------- |
| Pitch   | Moves your voice up or down, by up to an octave.                        |
| Formant | Makes the speaker sound larger or smaller without changing the pitch.   |
| Volume  | Loudness of the changed voice.                                          |
| Delay   | Shortest, Balanced and Clearest take \~21, \~32 and \~43 ms to process. |

## **Use it in Discord or a game**

Other apps can only listen to a microphone, so the voice has to go through a virtual cable such as [VB-CABLE](https://vb-audio.com/Cable/?utm_source=chatgpt.com).

Send vpch's output to **CABLE Input**, then choose **CABLE Output** as the microphone in the other app.

If the voice sounds choppy there, try turning off that app's own noise suppression first.