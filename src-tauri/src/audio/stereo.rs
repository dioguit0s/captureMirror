// Placas HDMI com o chip MS2109 (USB 534d:2109) se apresentam ao Windows como
// microfone mono a 96 kHz, mas mandam estéreo a 48 kHz, com as amostras dos dois
// canais intercaladas. O stream começa com uma amostra a mais (o driver do Linux
// descarta os 2 primeiros bytes dessa placa pelo mesmo motivo): sem pular essa
// amostra, esquerdo e direito saem trocados. Quando o Windows converte esse "mono
// 96k" para a saída, ele reamostra para 48k e mistura os dois canais, e o som
// sai mono.
//
// Por isso a placa abre no formato dela, sem conversão do Windows, e cada par de
// amostras vira aqui um quadro estéreo a 48 kHz, levado depois para a taxa e os
// canais da saída.

use std::collections::VecDeque;
use windows::Win32::Media::Audio::WAVEFORMATEX;

/// Taxa real do som que a placa manda.
const RATE: u32 = 48_000;

/// Formato que denuncia o estéreo intercalado: um canal a 96 kHz. Microfone mono
/// de verdade a 96 kHz não existe na prática.
pub fn is_interleaved(format: &WAVEFORMATEX) -> bool {
    format.nChannels == 1 && format.nSamplesPerSec == 2 * RATE
}

pub struct Interleaved {
    /// A primeira amostra do stream ainda não foi descartada.
    skip: bool,
    /// Canal esquerdo à espera do direito. Pacote de tamanho ímpar não troca os lados.
    left: Option<f32>,
    resampler: Resampler,
    channels: usize,
}

impl Interleaved {
    pub fn new(output_rate: u32, output_channels: usize) -> Interleaved {
        Interleaved { skip: true, left: None, resampler: Resampler::new(RATE, output_rate), channels: output_channels }
    }

    /// Uma amostra da placa. Os quadros prontos, já no formato da saída, vão para out.
    pub fn push(&mut self, sample: f32, out: &mut VecDeque<f32>) {
        if self.skip {
            self.skip = false;
            return;
        }
        let Some(left) = self.left.take() else {
            self.left = Some(sample);
            return;
        };
        let channels = self.channels;
        self.resampler.push([left, sample], |[l, r]| {
            if channels == 1 {
                out.push_back((l + r) * 0.5);
            } else {
                out.push_back(l);
                out.push_back(r);
                // Saída 5.1/7.1: o som vai só para a frente.
                out.extend(std::iter::repeat_n(0.0, channels - 2));
            }
        });
    }
}

/// Reamostrador cúbico (Catmull-Rom), para saídas que não estão em 48 kHz, como
/// fones a 44,1 kHz. Atrasa dois quadros (~0,04 ms).
struct Resampler {
    /// Quadros de entrada por quadro de saída.
    step: f64,
    /// Posição do próximo quadro de saída entre history[1] e history[2].
    position: f64,
    history: [[f32; 2]; 4],
}

impl Resampler {
    fn new(input_rate: u32, output_rate: u32) -> Resampler {
        Resampler { step: input_rate as f64 / output_rate as f64, position: 0.0, history: [[0.0; 2]; 4] }
    }

    fn push(&mut self, frame: [f32; 2], mut emit: impl FnMut([f32; 2])) {
        if self.step == 1.0 {
            emit(frame);
            return;
        }
        self.history.rotate_left(1);
        self.history[3] = frame;
        let [a, b, c, d] = self.history;
        while self.position < 1.0 {
            let t = self.position as f32;
            emit([cubic(a[0], b[0], c[0], d[0], t), cubic(a[1], b[1], c[1], d[1], t)]);
            self.position += self.step;
        }
        self.position -= 1.0;
    }
}

fn cubic(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    p1 + 0.5 * t * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// samples sem a amostra extra do começo, que é posta aqui.
    fn feed(output_rate: u32, channels: usize, samples: &[f32]) -> Vec<f32> {
        let mut split = Interleaved::new(output_rate, channels);
        let mut out = VecDeque::new();
        for &sample in std::iter::once(&9.0).chain(samples) {
            split.push(sample, &mut out);
        }
        out.into()
    }

    #[test]
    fn pula_a_amostra_extra_e_separa_os_lados() {
        assert_eq!(feed(48_000, 2, &[0.1, 0.2, 0.3, 0.4]), vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn saida_mono_mistura_e_surround_vai_para_a_frente() {
        let mono = feed(48_000, 1, &[0.2, 0.4]);
        assert!(mono.len() == 1 && (mono[0] - 0.3).abs() < 1e-6, "{mono:?}");
        assert_eq!(feed(48_000, 6, &[0.1, 0.2]), vec![0.1, 0.2, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn reamostra_mantendo_os_lados() {
        // 1 s de esquerdo constante e direito em silêncio, para 44,1 kHz.
        let samples: Vec<f32> = (0..96_000).map(|i| if i % 2 == 0 { 0.5 } else { 0.0 }).collect();
        let out = feed(44_100, 2, &samples);
        let frames = out.len() / 2;
        assert!((44_098..=44_100).contains(&frames), "{frames} quadros");
        for frame in out.chunks(2).skip(4) {
            assert!((frame[0] - 0.5).abs() < 1e-6 && frame[1].abs() < 1e-6, "{frame:?}");
        }
    }
}
