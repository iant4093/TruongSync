// The web view opens a print dialog for the app's own page on Ctrl+P (Windows) and Cmd+P (Mac),
// with Shift too. Nothing in the app prints, so the shortcut is turned off in every window.
// Import this once at the top of each page's entry file: `import './blockPrint';`.
window.addEventListener(
  'keydown',
  (event) => {
    if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
    if (event.code === 'KeyP' || event.key.toLowerCase() === 'p') event.preventDefault();
  },
  true,
);

export {};
