"""One voice's timings for the voice bench (dev/voice-bench/run.sh).

    bench.py kokoro --out DIR --voice af_heart --speak PATH --model PATH --voices PATH
    bench.py ming   --out DIR --voice US_Emma --repo DIR --weights DIR
    bench.py report --out DIR

Each engine reads the same listening scripts a sentence at a time, as the
app does, and writes DIR/<engine>.json and DIR/<engine>-<n>.wav. `report`
compares the two in markdown. Run each engine with its own venv's Python.
"""
import argparse
import io
import json
import os
import re
import subprocess
import sys
import threading
import time

import numpy as np
import soundfile

# Listening scripts in the shape Magnus writes them (chat_actions.rs
# LISTENING): short sentences, no symbols, numbers said as a person says them.
SCRIPTS = [
    "Done. I moved your call with Priya to Thursday at three.",
    "You have four unread emails that need you today. The most urgent is from "
    "Daniel Okafor at Northwind, who needs the signed contract by five this "
    "afternoon. The other three can wait until tomorrow.",
    "I looked through last month's invoices. Eleven were paid on time, two are "
    "overdue, and one is disputed. The overdue ones come to about four thousand "
    "two hundred dollars in total, and the larger of the two is from Acme "
    "Logistics, now nineteen days late. I drafted a polite reminder for each. "
    "Would you like me to send them, or would you rather read them first?",
    "The quarterly numbers look healthy. Revenue grew by twelve percent over "
    "the last quarter, mostly from the new enterprise plans. Costs rose too, "
    "but more slowly, so the margin improved by about two points. The one thing "
    "I would watch is churn among small customers, which ticked up in October.",
    "Hmm, I could not reach the shared drive just now. I will try again in a "
    "few minutes and let you know if it still fails.",
]
# Pieces made at once on the server (speech.rs SPEAKING).
SPEAKING_AT_ONCE = 2
# Calls made and thrown away before timing, so first-use setup is not counted.
WARMUP_CALLS = 1


def sentences(text):
    """The app's split (desktop/ui/app.js readAloud), without its 1500-character pieces."""
    return [s for s in re.split(r"(?<=[.!?])\s+", text) if s.strip()]


class Kokoro:
    """Production's path: a new `speak` process per sentence, MP3 back."""

    name = "kokoro"

    def __init__(self, a):
        self.cmd = [a.speak, "--model", a.model, "--voices", a.voices, "--voice", a.voice]
        self.label = f"Kokoro ({os.path.basename(a.model)}, {a.voice}), speak process per sentence, CPU"
        self.load_s = 0.0

    def say(self, text):
        p = subprocess.run(self.cmd, input=text.encode(), capture_output=True, check=False)
        if p.returncode != 0 or not p.stdout:
            raise RuntimeError(f"speak failed: {p.stderr.decode(errors='replace')[-500:]}")
        samples, rate = soundfile.read(io.BytesIO(p.stdout), dtype="float32")
        return samples, rate

    def gpu(self):
        return None


class Ming:
    """Ming-3.0-tts 0.5B held in one process, with a built-in voice."""

    name = "ming"

    def __init__(self, a):
        sys.path.insert(0, a.repo)
        import torch
        from ming_tts import MingTTS

        self.torch = torch
        self.device = "cuda:0" if torch.cuda.is_available() else "cpu"
        started = time.perf_counter()
        self.tts = MingTTS(a.weights, device=self.device, text_normalization=False)
        self.load_s = time.perf_counter() - started
        self.voice = a.voice
        where = torch.cuda.get_device_name(0) if self.device != "cpu" else "CPU"
        self.label = f"Ming-3.0-tts 0.5B ({a.voice}), one process, {where}, torch {torch.__version__}"
        if self.device != "cpu":
            torch.cuda.reset_peak_memory_stats()
        self.lock = threading.Lock() if os.environ.get("MING_SERIAL") else None

    def say(self, text):
        def run():
            wave = self.tts.synthesize(task="IP", text=text, controls={"ip": self.voice}, use_zero_spk_emb=True)
            if self.device != "cpu":
                self.torch.cuda.synchronize()
            return wave.float().cpu().numpy().reshape(-1), self.tts.sample_rate

        if self.lock:
            with self.lock:
                return run()
        return run()

    def gpu(self):
        if self.device == "cpu":
            return None
        return {"peak_gb": round(self.torch.cuda.max_memory_allocated() / 1e9, 2)}


def timed(engine, text):
    started = time.perf_counter()
    samples, rate = engine.say(text)
    made = time.perf_counter() - started
    return made, samples, rate


def read_script(engine, text):
    """One script a sentence at a time. Playback starts when the first is made;
    a sentence that takes longer to make than the one before it lasts is a stall."""
    parts, waves, rate = [], [], None
    for s in sentences(text):
        made, samples, rate = timed(engine, s)
        parts.append({"chars": len(s), "made_s": round(made, 3), "audio_s": round(len(samples) / rate, 3)})
        waves.append(samples)
    stall = sum(max(0.0, parts[i + 1]["made_s"] - parts[i]["audio_s"]) for i in range(len(parts) - 1))
    made = sum(p["made_s"] for p in parts)
    audio = sum(p["audio_s"] for p in parts)
    row = {
        "sentences": len(parts),
        "first_audio_s": parts[0]["made_s"],
        "made_s": round(made, 3),
        "audio_s": round(audio, 3),
        "compute_per_audio_s": round(made / audio, 3) if audio else None,
        "stall_s": round(stall, 3),
        "parts": parts,
    }
    return row, np.concatenate(waves), rate


def at_once(engine, text):
    """SPEAKING_AT_ONCE readers of the same script at the same time, as two
    people listening at once: how much slower each gets."""
    times, errors = [], []

    def one():
        try:
            started = time.perf_counter()
            for s in sentences(text):
                engine.say(s)
            times.append(time.perf_counter() - started)
        except Exception as e:  # reported, not raised: the bench goes on
            errors.append(repr(e)[-300:])

    threads = [threading.Thread(target=one) for _ in range(SPEAKING_AT_ONCE)]
    started = time.perf_counter()
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return {"readers": SPEAKING_AT_ONCE, "wall_s": round(time.perf_counter() - started, 3),
            "each_s": [round(t, 3) for t in times], "errors": errors}


def bench(engine, out):
    result = {"engine": engine.name, "label": engine.label, "load_s": round(engine.load_s, 3), "scripts": []}
    for _ in range(WARMUP_CALLS):
        engine.say(sentences(SCRIPTS[0])[0])
    for n, text in enumerate(SCRIPTS, 1):
        row, wave, rate = read_script(engine, text)
        soundfile.write(os.path.join(out, f"{engine.name}-{n}.wav"), wave, rate)
        result["scripts"].append(row)
        print(f"  script {n}: first audio {row['first_audio_s']} s, {row['compute_per_audio_s']} s per second of speech", flush=True)
    alone = next(r["made_s"] for r in result["scripts"] if r["sentences"] > 1)
    result["at_once"] = at_once(engine, next(t for t in SCRIPTS if len(sentences(t)) > 1))
    result["at_once"]["alone_s"] = alone
    result["gpu"] = engine.gpu()
    return result


def report(out):
    runs = {}
    for name in ("kokoro", "ming"):
        path = os.path.join(out, f"{name}.json")
        if os.path.exists(path):
            with open(path) as f:
                runs[name] = json.load(f)
    lines = ["# Voice bench: Ming-3.0-tts 0.5B against Kokoro", ""]
    for r in runs.values():
        lines.append(f"- **{r['engine']}**: {r['label']}" + (f". Did not finish: `{r['error']}`" if r.get("error") else ""))
    lines += ["", "| Script | Sentences | Engine | First audio (s) | Compute per second of speech | Stall (s) | Speech (s) |", "|---|---|---|---|---|---|---|"]
    for i in range(len(SCRIPTS)):
        for r in runs.values():
            if i < len(r.get("scripts", [])):
                s = r["scripts"][i]
                lines.append(f"| {i + 1} | {s['sentences']} | {r['engine']} | {s['first_audio_s']} | {s['compute_per_audio_s']} | {s['stall_s']} | {s['audio_s']} |")
    lines += ["", "| Engine | Load (s) | Mean first audio (s) | Compute per second of speech | Two readers at once | GPU peak |", "|---|---|---|---|---|---|"]
    for r in runs.values():
        s = r.get("scripts", [])
        if not s:
            continue
        first = sum(x["first_audio_s"] for x in s) / len(s)
        per = sum(x["made_s"] for x in s) / sum(x["audio_s"] for x in s)
        o = r.get("at_once", {})
        two = f"{o.get('wall_s')} s vs {o.get('alone_s')} s alone" + (f", errors: {len(o['errors'])}" if o.get("errors") else "")
        gpu = f"{r['gpu']['peak_gb']} GB" if r.get("gpu") else "none"
        lines.append(f"| {r['engine']} | {r['load_s']} | {first:.2f} | {per:.3f} | {two} | {gpu} |")
    lines += ["", "Compute per second of speech under 1 keeps up with playback. "
              "Listen to `kokoro-<n>.wav` and `ming-<n>.wav` side by side for realism."]
    print("\n".join(lines))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("engine", choices=["kokoro", "ming", "report"])
    p.add_argument("--out", required=True)
    p.add_argument("--voice")
    p.add_argument("--speak")
    p.add_argument("--model")
    p.add_argument("--voices")
    p.add_argument("--repo")
    p.add_argument("--weights")
    a = p.parse_args()
    os.makedirs(a.out, exist_ok=True)
    if a.engine == "report":
        report(a.out)
        return
    path = os.path.join(a.out, f"{a.engine}.json")
    try:
        engine = Kokoro(a) if a.engine == "kokoro" else Ming(a)
        result = bench(engine, a.out)
    except Exception as e:  # kept in the JSON for the report, then raised
        with open(path, "w") as f:
            json.dump({"engine": a.engine, "label": a.engine, "load_s": 0, "error": repr(e)[-1000:]}, f, indent=1)
        raise
    with open(path, "w") as f:
        json.dump(result, f, indent=1)


if __name__ == "__main__":
    main()
