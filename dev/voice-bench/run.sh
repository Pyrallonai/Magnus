#!/bin/sh
# Ming-3.0-tts 0.5B against Kokoro, the server's read-aloud voice today
# (docs/proposals/2026-12-02-voice.md). Run it on Strix Beta:
#
#     ci/on-strix-beta.sh voice-bench sh dev/voice-bench/run.sh
#
# or on Strix Beta itself, from a checkout: sh dev/voice-bench/run.sh
#
# Both voices read the same listening scripts, one sentence at a time, as
# the app asks for them (desktop/ui/app.js readAloud). Kokoro runs as
# production runs it: the `speak` program, a new process for each sentence.
# Ming runs in one process holding the model, on the GPU when PyTorch sees
# one and on the CPU otherwise. The report says which.
#
# Everything is kept under $MAGNUS_VOICE_BENCH (default ~/magnus-voice-bench):
# the venvs, the Ming source and weights, Kokoro, and each run's results in
# results/<UTC time>/ (report.md, the JSON, and a WAV of every script in each
# voice to listen to). A second run reuses what the first installed.
#
# Overrides:
#   TORCH_INDEX   PyTorch wheels for the GPU (default AMD's gfx1151 index,
#                 for Strix Halo). Set it to https://download.pytorch.org/whl/cpu
#                 to force the CPU.
#   PYTHON        the Python for Ming's venv (default python3.12, else python3)
#   KOKORO_VOICE  default af_heart, the server's voice
#   MING_VOICE    default US_Emma, Ming's built-in American English voice
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
work=${MAGNUS_VOICE_BENCH:-$HOME/magnus-voice-bench}
torch_index=${TORCH_INDEX:-https://repo.amd.com/rocm/whl/gfx1151/}
kokoro_voice=${KOKORO_VOICE:-af_heart}
ming_voice=${MING_VOICE:-US_Emma}
# Ming-3.0-tts at the commit this bench was written against (2026-12-02).
ming_repo=https://github.com/inclusionAI/Ming-3.0-tts
ming_commit=c88c023ea6ccc08fd1e7a1d289cb6246c21deff1
ming_weights=inclusionAI/Ming-3.0-tts-0.5b
out=$work/results/$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$work" "$out"
log=$out/install.log
echo "voice bench: work in $work, results in $out"

# Kokoro, installed by the server's own script into the bench's folder.
kokoro=$work/kokoro
if [ ! -x "$kokoro/speak" ]; then
  echo "installing Kokoro (config/install-voice.sh)..."
  MAGNUS_VOICE_DIR=$kokoro bash "$root/config/install-voice.sh" "$kokoro_voice" >>"$log" 2>&1 || { echo "Kokoro did not install; see $log" >&2; exit 1; }
fi
kokoro_model=$(ls "$kokoro"/kokoro-v*.onnx | head -1)
kokoro_voices=$(ls "$kokoro"/voices-v*.bin | head -1)

# Ming: its source at the pinned commit, its weights, and a venv of its own.
ming=$work/ming
if [ ! -d "$ming/src/.git" ]; then
  echo "fetching Ming-3.0-tts source..."
  git clone -q "$ming_repo" "$ming/src"
fi
git -C "$ming/src" fetch -q origin "$ming_commit" 2>/dev/null || true
git -C "$ming/src" checkout -q "$ming_commit"
if [ ! -x "$ming/venv/bin/python" ]; then
  py=${PYTHON:-$(command -v python3.12 || command -v python3)}
  echo "making Ming's venv with $("$py" --version)..."
  "$py" -m venv "$ming/venv"
fi
mp=$ming/venv/bin/python
if ! "$mp" -c "import torch" 2>/dev/null; then
  echo "installing PyTorch from $torch_index ..."
  "$mp" -m pip install -q --upgrade pip >>"$log" 2>&1
  "$mp" -m pip install -q --index-url "$torch_index" torch torchaudio >>"$log" 2>&1 || { echo "PyTorch did not install from $torch_index; see $log" >&2; exit 1; }
fi
if ! "$mp" -c "import transformers, diffusers, x_transformers" 2>/dev/null; then
  echo "installing Ming's requirements (PyTorch kept as installed)..."
  # Ming pins torch 2.6 for CUDA; the GPU's own build stays.
  grep -v -E '^(torch|torchaudio)([=<> ]|$)' "$ming/src/requirements.txt" >"$ming/requirements-no-torch.txt"
  "$mp" -m pip install -q -r "$ming/requirements-no-torch.txt" "huggingface_hub[cli]" >>"$log" 2>&1 || { echo "Ming's requirements did not install; see $log" >&2; exit 1; }
fi
if [ ! -f "$ming/weights/config.json" ]; then
  echo "downloading $ming_weights (about 3 GB)..."
  "$mp" -c "from huggingface_hub import snapshot_download; snapshot_download('$ming_weights', local_dir='$ming/weights')" >>"$log" 2>&1 || { echo "the Ming weights did not download; see $log" >&2; exit 1; }
fi

echo "Kokoro ($kokoro_voice)..."
"$kokoro/venv/bin/python" "$here/bench.py" kokoro --out "$out" --voice "$kokoro_voice" \
  --speak "$kokoro/speak" --model "$kokoro_model" --voices "$kokoro_voices"
echo "Ming-3.0-tts 0.5B ($ming_voice)..."
"$mp" "$here/bench.py" ming --out "$out" --voice "$ming_voice" \
  --repo "$ming/src" --weights "$ming/weights" || echo "Ming did not finish; its error is in $out/ming.json" >&2
"$kokoro/venv/bin/python" "$here/bench.py" report --out "$out" | tee "$out/report.md"
echo "results and samples: $out"
