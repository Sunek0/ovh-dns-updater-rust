'use strict';

// Loaded in <head> without `defer`, so a stored theme is applied before the first paint.
// Without a stored choice the UI follows the system preference.
(() => {
  const STORAGE_KEY = 'ovh-dns-updater.theme';
  const root = document.documentElement;
  const systemDark = window.matchMedia('(prefers-color-scheme: dark)');

  function readStoredTheme() {
    try {
      const value = window.localStorage.getItem(STORAGE_KEY);
      return value === 'light' || value === 'dark' ? value : null;
    } catch {
      return null;
    }
  }

  function storeTheme(theme) {
    try {
      window.localStorage.setItem(STORAGE_KEY, theme);
    } catch {
      // localStorage can be unavailable in private/restricted contexts.
    }
  }

  function currentTheme() {
    return root.dataset.theme || (systemDark.matches ? 'dark' : 'light');
  }

  const storedTheme = readStoredTheme();
  if (storedTheme) root.dataset.theme = storedTheme;

  document.addEventListener('DOMContentLoaded', () => {
    const button = document.getElementById('theme-toggle');

    function render() {
      const dark = currentTheme() === 'dark';
      const label = dark ? 'Cambiar a tema claro' : 'Cambiar a tema oscuro';
      button.setAttribute('aria-label', label);
      button.title = label;
      // The icon shows the theme the button switches to.
      button.querySelector('.icon-sun').toggleAttribute('hidden', !dark);
      button.querySelector('.icon-moon').toggleAttribute('hidden', dark);
    }

    button.addEventListener('click', () => {
      const next = currentTheme() === 'dark' ? 'light' : 'dark';
      root.dataset.theme = next;
      storeTheme(next);
      render();
    });
    systemDark.addEventListener('change', render);
    render();
  });
})();
