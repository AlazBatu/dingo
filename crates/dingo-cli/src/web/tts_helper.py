import contextlib
import io
import json
import sys

def main():
    # Bytes, because Windows would decode the text with the system code page.
    payload = json.loads(sys.stdin.buffer.read())
    text = payload["text"]
    voice = payload.get("voice", "F1")
    lang = payload.get("lang", "tr")

    # Suppress any library logs/progress bars so stdout holds pure WAV bytes.
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        import soundfile as sf
        from supertonic import TTS

        tts = TTS(model="supertonic-3", auto_download=False)
        style = tts.get_voice_style(voice_name=voice)
        wav, _dur = tts.synthesize(
            text=text,
            voice_style=style,
            total_steps=8,
            speed=1.0,
            lang=lang,
        )
        audio = wav.squeeze()
        buf = io.BytesIO()
        sf.write(buf, audio, tts.sample_rate, format="WAV", subtype="PCM_16")

    sys.stdout.buffer.write(buf.getvalue())
    sys.stdout.buffer.flush()

if __name__ == "__main__":
    main()
