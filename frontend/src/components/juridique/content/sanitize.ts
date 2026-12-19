// ============================================================================
// Juridix — Assistant IA juridique desktop
// Licence : GNU Affero General Public License v3.0 (AGPL-3.0)
// ============================================================================

// Sanitiseur HTML des contenus tiers (Légifrance, Judilibre, pièces, sorties d'outils).
// Conserve la sémantique Légifrance (articleNote, sommaire, renvois…) et élimine tout
// ce qui peut exécuter du JS. S'appuie sur DOMPurify (maintenu, protégé contre les
// mutations de parseur) avec la même liste blanche que l'ancien sanitiseur maison,
// qui laissait passer par exemple `href="java&#10;script:…"` (espace blanc dans le schéma).

import createDOMPurify from 'dompurify';

// Instance dédiée : les hooks ci-dessous ne touchent pas une autre utilisation de DOMPurify.
const purify = createDOMPurify(window);

const ALLOWED_TAGS = [
  'p', 'br', 'hr', 'div', 'section', 'article', 'aside', 'header', 'footer', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'ul', 'ol', 'li', 'dl', 'dt', 'dd', 'table', 'thead', 'tbody', 'tfoot', 'tr', 'th', 'td', 'caption', 'colgroup', 'col', 'strong', 'b', 'em', 'i', 'u', 's', 'del', 'ins', 'mark', 'abbr', 'cite', 'q', 'sub', 'sup', 'span', 'a', 'blockquote', 'pre', 'code', 'kbd', 'samp', 'var', 'details', 'summary', 'figure', 'figcaption', 'time', 'small',
];

const ALLOWED_ATTR = [
  'href', 'title', 'target', 'rel', 'datetime', 'colspan', 'rowspan', 'scope', 'span',
  'class', 'id', 'lang', 'dir',
];

// Balises retirées AVEC leur contenu (le reste est retiré en gardant le texte).
const DROP_WITH_CONTENT = [
  'script', 'style', 'svg', 'math', 'form', 'input', 'button', 'select', 'textarea',
  'iframe', 'frame', 'object', 'embed', 'applet', 'link', 'meta', 'base', 'template',
];

purify.addHook('afterSanitizeAttributes', (node) => {
  if (node.tagName !== 'A') return;
  const href = node.getAttribute('href') ?? '';
  // Liens externes : nouvel onglet, sans accès à window.opener.
  if (/^https?:/i.test(href)) node.setAttribute('target', '_blank');
  else if (node.getAttribute('target') !== '_blank') node.removeAttribute('target');
  if (node.getAttribute('target') === '_blank') node.setAttribute('rel', 'noopener noreferrer');
});

/** Sanitise un HTML brut et retourne du HTML sûr. */
export function sanitizeHtml(html: string): string {
  if (!html) return '';
  return String(
    purify.sanitize(html, {
      ALLOWED_TAGS,
      ALLOWED_ATTR,
      ALLOW_DATA_ATTR: true,
      ALLOW_ARIA_ATTR: false,
      ADD_FORBID_CONTENTS: DROP_WITH_CONTENT,
    }),
  );
}
