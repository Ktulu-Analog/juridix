// ============================================================================
// Juridix — Assistant IA juridique desktop
// Licence : GNU Affero General Public License v3.0 (AGPL-3.0)
// ============================================================================

// Nettoyage des SVG non fiables (générés par le LLM, donc potentiellement sous
// l'influence d'un contexte empoisonné). Extrait de MarkdownComponents pour pouvoir
// être testé sans charger Mermaid/ECharts.

import createDOMPurify from 'dompurify';

const purify = createDOMPurify(window);

// Éléments SVG autorisés (liste blanche). Tout le reste — <script>,
// <foreignObject>, <iframe>, <animate>/<set> (qui peuvent réécrire un href),
// <a>, <image>… — est supprimé avec son contenu.
const SVG_ALLOWED_TAGS = new Set([
  'svg', 'g', 'defs', 'symbol', 'use', 'title', 'desc', 'style',
  'path', 'rect', 'circle', 'ellipse', 'line', 'polyline', 'polygon',
  'text', 'tspan', 'textpath',
  'lineargradient', 'radialgradient', 'stop', 'pattern', 'clippath', 'mask', 'marker',
  'filter', 'feblend', 'fecolormatrix', 'fecomponenttransfer', 'fecomposite',
  'feconvolvematrix', 'fediffuselighting', 'fedisplacementmap', 'fedropshadow',
  'feflood', 'fefunca', 'fefuncb', 'fefuncg', 'fefuncr', 'fegaussianblur',
  'femerge', 'femergenode', 'femorphology', 'feoffset', 'fespecularlighting',
  'fetile', 'feturbulence', 'fedistantlight', 'fepointlight', 'fespotlight',
]);

/** Retire d'un texte CSS ce qui permet de charger des ressources externes. */
function cleanSvgCss(css: string): string {
  return css
    .replace(/@import[^;]*;?/gi, '')
    .replace(/url\(\s*(['"]?)(?!#)[^)]*\)/gi, 'none')
    .replace(/expression\s*\(/gi, '')
    .replace(/javascript:/gi, '');
}

/**
 * Nettoie un SVG non fiable (généré par le LLM) en travaillant sur le DOM,
 * pas par regex : liste blanche d'éléments, suppression de tous les attributs
 * d'événements (on*), des href/xlink:href qui ne pointent pas vers un id local,
 * et des url() externes dans les styles.
 */
export function sanitizeSvgMarkup(raw: string): string {
  // Le parseur HTML est tolérant aux SVG mal formés (contrairement au XML strict).
  const doc = new DOMParser().parseFromString(raw, 'text/html');
  const root = doc.querySelector('svg');
  if (!root) return '';

  type DomEl = HTMLElement | SVGElement;
  const walk = (el: DomEl) => {
    for (const child of Array.from(el.children) as DomEl[]) {
      const tag = child.localName.toLowerCase();
      if (!SVG_ALLOWED_TAGS.has(tag)) {
        child.remove();
        continue;
      }
      if (tag === 'style') {
        child.textContent = cleanSvgCss(child.textContent ?? '');
      }
      walk(child);
    }
    for (const attr of Array.from(el.attributes)) {
      const name = attr.name.toLowerCase();
      const value = attr.value;
      if (name.startsWith('on')) { el.removeAttribute(attr.name); continue; }
      if (name === 'href' || name === 'xlink:href') {
        if (!value.trim().startsWith('#')) el.removeAttribute(attr.name);
        continue;
      }
      if (/javascript:|data:text\/html/i.test(value)) { el.removeAttribute(attr.name); continue; }
      if (name === 'style') el.setAttribute(attr.name, cleanSvgCss(value));
    }
  };
  walk(root);
  // Seconde passe : DOMPurify (profil SVG) en défense en profondeur. `use` reste permis
  // (le parcours ci-dessus a déjà réduit ses href aux ancres locales) ; les éléments
  // d'animation, `foreignObject`, `a` et `image` restent interdits.
  return String(
    purify.sanitize(root.outerHTML, {
      USE_PROFILES: { svg: true, svgFilters: true },
      ADD_TAGS: ['use'],
      FORBID_TAGS: ['a', 'image', 'foreignObject', 'animate', 'animateMotion', 'animateTransform', 'set', 'script', 'iframe'],
    }),
  );
}
