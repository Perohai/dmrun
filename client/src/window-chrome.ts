import { $ } from './dom.js';
import { labelControl, type TextKey } from './shell.js';

export const POPOUT_ICON_SVG =
  '<svg width="13" height="13" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
  '<path d="M5.5 2.5H3a1 1 0 0 0-1 1v7.5a1 1 0 0 0 1 1h7.5a1 1 0 0 0 1-1V8.5"/>' +
  '<path d="M8 2.5h3.5V6"/>' +
  '<path d="M6.5 7.5 11.5 2.5"/>' +
  '</svg>';

export function windowButton(symbol: string, label: TextKey, run: () => void): HTMLButtonElement {
  const button = document.createElement('button');
  button.type = 'button';
  // Use the same font-independent artwork as the toolbar in both shells.
  const icon = label === 'windowRecenter' && document.querySelector('#btn-center-windows svg');
  if (icon) button.append(icon.cloneNode(true));
  else if (label === 'windowPopOut') button.innerHTML = POPOUT_ICON_SVG;
  else button.textContent = symbol;
  labelControl(button, label);
  button.onclick = run;
  return button;
}

export function nameRestoreButton(button: HTMLButtonElement, title: string) {
  button.textContent = title;
  labelControl(button, 'windowRestore', { name: title });
}

export function windowRestoreButton(title: string, restore: () => void): HTMLButtonElement {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'shell-btn';
  nameRestoreButton(button, title);
  button.onclick = restore;
  $('window-shelf').append(button);
  return button;
}
