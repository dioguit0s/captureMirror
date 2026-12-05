// Seletor próprio, conforme o protótipo. Com o <select> nativo, o Chromium não avisa
// quando a lista abre ou fecha, e o overlay não saberia se pode sumir.
const CHEVRON = { up: 'M6 15l6-6 6 6', down: 'M6 9l6 6 6-6' };
const CHECK = '<svg class="cm-i" viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12l5 5 9-10"></path></svg>';

let openInstance = null;

export const isMenuOpen = () => openInstance !== null;

// composedPath, e não contains: um clique que redesenha a lista tira o alvo da página.
document.addEventListener('click', (event) => {
  if (openInstance && !event.composedPath().includes(openInstance.root)) openInstance.close();
});

export function closeOpenMenu() {
  if (!openInstance) return false;
  openInstance.close({ refocus: true });
  return true;
}

// root já existe no HTML. icon é o SVG opcional mostrado antes do nome.
export function createSelect(root, { label, direction, icon = '', onChange }) {
  root.classList.add('cm-select');
  root.innerHTML = `
    <button type="button" class="cm-select-btn" aria-haspopup="listbox" aria-expanded="false">
      ${icon}
      <span class="cm-select-name"></span>
      <svg class="cm-i" viewBox="0 0 24 24" aria-hidden="true"><path d="${CHEVRON[direction]}"></path></svg>
    </button>
    <div class="cm-menu ${direction}" role="listbox" hidden></div>`;
  const button = root.querySelector('button');
  const name = root.querySelector('.cm-select-name');
  const menu = root.querySelector('.cm-menu');
  button.setAttribute('aria-label', label);
  menu.setAttribute('aria-label', label);

  let value = '';
  let signature = null;

  const optionButtons = () => [...menu.querySelectorAll('button')];

  const instance = {
    root,
    close({ refocus = false } = {}) {
      if (openInstance !== instance) return;
      openInstance = null;
      menu.hidden = true;
      button.setAttribute('aria-expanded', 'false');
      if (refocus) button.focus();
      else if (root.contains(document.activeElement)) document.activeElement.blur();
      root.dispatchEvent(new Event('menuclose', { bubbles: true }));
    },
    get value() {
      return value;
    },
    // fallbackLabel aparece quando o valor atual não está entre as opções.
    setOptions(options, newValue, fallbackLabel = '') {
      value = newValue;
      const selected = options.find((option) => option.value === value);
      name.textContent = selected?.label ?? fallbackLabel;
      button.title = name.textContent;
      button.disabled = options.length === 0;
      if (button.disabled) instance.close();

      const newSignature = JSON.stringify([options, value]);
      if (newSignature === signature) return;
      signature = newSignature;
      menu.replaceChildren(
        ...options.map((option) => {
          const item = document.createElement('button');
          item.type = 'button';
          item.className = 'cm-option';
          item.role = 'option';
          item.title = option.label;
          item.setAttribute('aria-selected', String(option.value === value));
          item.innerHTML = `<span class="cm-option-check">${option.value === value ? CHECK : ''}</span><span class="cm-select-name"></span>`;
          // Nomes de dispositivo vêm de fora do app: sempre como texto, nunca como HTML.
          item.querySelector('.cm-select-name').textContent = option.label;
          item.addEventListener('click', (event) => {
            instance.close({ refocus: event.detail === 0 });
            if (option.value !== value) {
              value = option.value;
              onChange(value);
            }
          });
          return item;
        }),
      );
    },
  };

  button.addEventListener('click', (event) => {
    if (openInstance === instance) {
      instance.close({ refocus: event.detail === 0 });
      return;
    }
    openInstance?.close();
    openInstance = instance;
    menu.hidden = false;
    button.setAttribute('aria-expanded', 'true');
    (menu.querySelector('[aria-selected="true"]') ?? menu.querySelector('button'))?.focus();
  });

  menu.addEventListener('keydown', (event) => {
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    event.preventDefault();
    const items = optionButtons();
    const step = event.key === 'ArrowDown' ? 1 : -1;
    const next = (items.indexOf(document.activeElement) + step + items.length) % items.length;
    items[next].focus();
  });

  return instance;
}

// Lista de marcar que fica aberta enquanto se marca, com o mesmo controle de
// abrir e fechar do seletor. items: [{ id, name, checked, active }].
// onOpen é chamado ao abrir (e a cada 2 s enquanto aberta), para atualizar a lista.
export function createChecklist(root, { label, icon, title, note, empty, onOpen, onToggle }) {
  root.classList.add('cm-select', 'cm-checklist');
  root.innerHTML = `
    <button type="button" class="cm-mute" aria-haspopup="true" aria-expanded="false">
      ${icon}
      <span class="cm-badge" hidden></span>
    </button>
    <div class="cm-menu up end" role="group" hidden>
      <div class="cm-menu-head"></div>
      <div class="cm-menu-list"></div>
      <p class="cm-menu-note"></p>
    </div>`;
  const button = root.querySelector('button');
  const badge = root.querySelector('.cm-badge');
  const menu = root.querySelector('.cm-menu');
  const list = root.querySelector('.cm-menu-list');
  root.querySelector('.cm-menu-head').textContent = title;
  root.querySelector('.cm-menu-note').textContent = note;
  menu.setAttribute('aria-label', title);

  let poll = null;
  let signature = null;
  let loaded = false;

  const rows = () => [...list.querySelectorAll('button')];

  // Antes da primeira resposta, linhas de esqueleto em vez de lista vazia.
  list.innerHTML = '<div class="cm-option cm-skeleton"></div><div class="cm-option cm-skeleton"></div>';

  const instance = {
    root,
    close({ refocus = false } = {}) {
      if (openInstance !== instance) return;
      openInstance = null;
      clearInterval(poll);
      menu.hidden = true;
      button.setAttribute('aria-expanded', 'false');
      if (refocus) button.focus();
      else if (root.contains(document.activeElement)) document.activeElement.blur();
      root.dispatchEvent(new Event('menuclose', { bubbles: true }));
    },
    // summary: texto do botão para leitores de tela e dica; count: número no selo.
    setItems(items, { summary, count }) {
      loaded = true;
      button.setAttribute('aria-label', `${label}: ${summary}`);
      button.title = `${label}: ${summary}`;
      badge.textContent = String(count);
      badge.hidden = count === 0;
      root.classList.toggle('has-excluded', count > 0);

      const newSignature = JSON.stringify(items);
      if (newSignature === signature) return;
      signature = newSignature;
      const focused = document.activeElement?.dataset.id;
      if (!items.length) {
        const message = document.createElement('p');
        message.className = 'cm-menu-empty';
        message.textContent = empty;
        list.replaceChildren(message);
        return;
      }
      list.replaceChildren(
        ...items.map((item) => {
          const row = document.createElement('button');
          row.type = 'button';
          row.className = 'cm-option cm-check-row';
          row.role = 'menuitemcheckbox';
          row.dataset.id = item.id;
          row.title = item.name;
          row.setAttribute('aria-checked', String(item.checked));
          row.classList.toggle('is-idle', !item.active);
          row.innerHTML = `<span class="cm-box">${CHECK}</span><span class="cm-select-name"></span><span class="cm-row-state"></span>`;
          // Nomes de app vêm de fora do app: sempre como texto, nunca como HTML.
          row.querySelector('.cm-select-name').textContent = item.name;
          row.querySelector('.cm-row-state').textContent = item.checked ? '' : 'fora';
          row.addEventListener('click', () => onToggle(item));
          return row;
        }),
      );
      if (focused) rows().find((row) => row.dataset.id === focused)?.focus();
    },
  };

  button.addEventListener('click', (event) => {
    if (openInstance === instance) {
      instance.close({ refocus: event.detail === 0 });
      return;
    }
    openInstance?.close();
    openInstance = instance;
    menu.hidden = false;
    button.setAttribute('aria-expanded', 'true');
    onOpen();
    poll = setInterval(onOpen, 2000);
    if (loaded) rows()[0]?.focus();
  });

  menu.addEventListener('keydown', (event) => {
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    event.preventDefault();
    const items = rows();
    if (!items.length) return;
    const step = event.key === 'ArrowDown' ? 1 : -1;
    const next = (items.indexOf(document.activeElement) + step + items.length) % items.length;
    items[next].focus();
  });

  return instance;
}
