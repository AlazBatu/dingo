// Runs in front of every page that a user runs from the file preview. It only makes up for what
// a picture of the page cannot show; nothing that protects anybody depends on it.
(() => {
  // The page opens on a key press. A command would wait for the page to finish, and one that never
  // does would hold up every later command.
  if (location.href === 'about:blank') {
    addEventListener('keydown', () => location.replace(PAGE), { once: true });
    return;
  }
  // The list of a `select` is a window of the system, which is not in the picture. This way the
  // page draws it.
  const lists = new CSSStyleSheet();
  lists.replaceSync('select:not([multiple], [size]), select:not([multiple], [size])::picker(select) { appearance: base-select !important }');
  document.adoptedStyleSheets = [...document.adoptedStyleSheets, lists];
  // There is one view, so a new tab would open where nobody sees it.
  const stay = (event) => {
    const from = event.composedPath().find((node) => node.localName === 'a' || node.localName === 'form');
    if (from && from.target) from.target = '_self';
  };
  addEventListener('click', stay, true);
  addEventListener('submit', stay, true);
  window.open = (url) => {
    if (url) location.href = url;
    return null;
  };
})();
