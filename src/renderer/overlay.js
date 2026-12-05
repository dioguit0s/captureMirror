import { isMenuOpen } from './select.js';

const HIDE_DELAY_MS = 2000;

// Overlay e cursor aparecem com o mouse e somem juntos quando ele para.
export function createOverlay(overlay) {
  let enabled = false;
  let timer = null;
  let lastX = null;
  let lastY = null;

  function hide() {
    // Com uma lista aberta, o overlay espera: fechá-la chama show() de novo.
    if (isMenuOpen()) return;
    if (overlay.contains(document.activeElement)) document.activeElement.blur();
    overlay.classList.remove('on');
    overlay.inert = true;
    document.body.classList.toggle('idle', enabled);
  }

  function show() {
    document.body.classList.remove('idle');
    if (!enabled) return;
    overlay.classList.add('on');
    overlay.inert = false;
    clearTimeout(timer);
    timer = setTimeout(hide, HIDE_DELAY_MS);
  }

  document.addEventListener('mousemove', ({ screenX, screenY }) => {
    // O Windows às vezes dispara mousemove sem o mouse ter saído do lugar.
    if (screenX === lastX && screenY === lastY) return;
    lastX = screenX;
    lastY = screenY;
    show();
  });

  overlay.addEventListener('menuclose', show);

  // Depois de usar um controle com o mouse, o foco volta para a página, e o
  // overlay pode sumir no tempo normal. Pelo teclado, o foco fica onde está.
  overlay.addEventListener('click', ({ target, detail }) => {
    if (detail) target.closest('.cm-mute, .cm-chip')?.blur();
  });
  overlay.addEventListener('pointerup', ({ target }) => {
    if (target.matches('input')) target.blur();
  });

  return {
    show,
    setEnabled(value) {
      if (enabled === value) return;
      enabled = value;
      clearTimeout(timer);
      if (enabled) show();
      else hide();
    },
  };
}

// Medidor de FPS em tempo real, no canto da tela. Três números separam onde os
// quadros se perdem:
// - na tela: quadros que o vídeo de fato exibiu (requestVideoFrameCallback);
// - placa: quadros que a fonte produziu (track.stats.totalFrames);
// - entregues: os que chegaram à faixa, sem os descartados no caminho.
// O getSettings() não serve para isso: ele repete o modo pedido, não o real.
// Só mede enquanto está ligado, para não custar nada no resto do tempo.
const SAMPLE_MS = 500;
const WINDOW_MS = 1000;

const formatRate = (rate) =>
  rate.toLocaleString('pt-BR', { minimumFractionDigits: 1, maximumFractionDigits: 1 });

export function createFpsMeter(panel, video) {
  const screenValue = panel.querySelector('#fps-screen');
  const sourceValue = panel.querySelector('#fps-source');
  const resolution = panel.querySelector('#fps-resolution');
  let interval = null;
  let frameRequest = null;
  let presented = 0;
  let samples = [];
  let on = false;

  const countFrame = (now, metadata) => {
    presented = metadata.presentedFrames;
    frameRequest = video.requestVideoFrameCallback(countFrame);
  };

  // Taxa entre a amostra mais antiga da janela e a atual. Sem janela cheia
  // ainda, usa o que tiver, para o número aparecer logo.
  const rate = (latest, key) => {
    const oldest = samples[0];
    const seconds = (latest.time - oldest.time) / 1000;
    if (seconds <= 0 || latest[key] == null || oldest[key] == null) return null;
    return Math.max(0, latest[key] - oldest[key]) / seconds;
  };

  const sample = () => {
    const track = video.srcObject?.getVideoTracks()[0];
    const stats = track?.stats;
    const latest = {
      time: performance.now(),
      track,
      presented,
      total: stats?.totalFrames,
      delivered: stats?.deliveredFrames,
    };
    // Faixa nova (troca de placa ou de modo): a contagem recomeça.
    const previous = samples.at(-1);
    if (previous && (previous.track !== track || presented < previous.presented)) samples = [];
    samples.push(latest);
    while (samples.length > 2 && latest.time - samples[1].time >= WINDOW_MS) samples.shift();
    render(latest);
  };

  const render = (latest) => {
    const { track } = latest;
    const settings = track?.getSettings();
    resolution.textContent = settings?.width ? `${settings.width} x ${settings.height}` : '—';
    const screen = track ? rate(latest, 'presented') : null;
    screenValue.textContent = screen == null ? '—' : formatRate(screen);

    const total = rate(latest, 'total');
    const delivered = rate(latest, 'delivered');
    sourceValue.hidden = total == null;
    if (total != null) {
      sourceValue.textContent = `placa ${formatRate(total)} · entregues ${formatRate(delivered ?? 0)}`;
    }
    // Abaixo de 90% do que chegou à faixa, a tela está perdendo quadros. A
    // diferença entre placa e entregues não conta: na MS2109 em 1080p, metade
    // dos quadros da placa vem vazia, e isso é limite dela, não do app.
    panel.classList.toggle('is-low', screen != null && delivered != null && delivered > 0 && screen < delivered * 0.9);
  };

  const start = () => {
    samples = [];
    presented = 0;
    screenValue.textContent = '—';
    sourceValue.hidden = true;
    resolution.textContent = '—';
    frameRequest = video.requestVideoFrameCallback(countFrame);
    sample();
    interval = setInterval(sample, SAMPLE_MS);
  };

  const stop = () => {
    clearInterval(interval);
    video.cancelVideoFrameCallback(frameRequest);
  };

  return {
    get on() {
      return on;
    },
    setOn(value) {
      if (on === value) return;
      on = value;
      panel.classList.toggle('on', on);
      panel.setAttribute('aria-hidden', String(!on));
      if (on) start();
      else stop();
    },
  };
}
