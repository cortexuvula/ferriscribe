//! Check the silence gate against a real WAV file.
//!
//! Usage: `cargo run -p medical-stt-providers --example quiet_gate_check -- <file.wav>`
//!
//! Prints the loaded duration, the peak one-second RMS, the boost applied, and
//! how many samples survive the gate. Use it to confirm a recording the app
//! reported as "entire recording is silent" is kept in full after the boost.

use medical_core::types::AudioData;
use medical_stt_providers::audio_prep;

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: quiet_gate_check <file.wav>");
    let mut reader = hound::WavReader::open(&path).expect("open wav");
    let spec = reader.spec();
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.expect("read sample") as f32 / 32_768.0)
        .collect();
    let audio = AudioData {
        samples,
        sample_rate: spec.sample_rate,
        channels: spec.channels as u16,
    };

    let mut pcm = audio_prep::to_16k_mono_f32(&audio);
    let total = pcm.len();
    let gain = audio_prep::boost_quiet_audio(&mut pcm);
    let kept = audio_prep::trim_trailing_silence(&pcm, audio_prep::SILENCE_RMS);

    println!("duration_secs      {}", total as f64 / 16_000.0);
    println!("boost_gain         {gain}");
    println!("samples_total      {total}");
    println!("samples_kept       {}", kept.len());
    println!(
        "verdict            {}",
        if kept.len() > 8_000 {
            "KEPT"
        } else {
            "STUBBED (treated as silent)"
        }
    );
}
