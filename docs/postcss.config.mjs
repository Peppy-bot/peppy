// @ts-check
/**
 * Vite runs this PostCSS configuration on every stylesheet of the site,
 * Starlight's and the components' included.
 *
 * Every colour of the site is a light-dark() pair (src/styles/theme.css).
 * postcss-light-dark-function gives browsers without light-dark() (before
 * Chrome 123, Firefox 120 and Safari 17.5) the same colours through custom
 * property toggles that follow each `color-scheme` declaration, so the system
 * scheme and a pinned one both apply there too. Newer browsers keep the
 * native function.
 */
import postcssLightDarkFunction from '@csstools/postcss-light-dark-function';

export default {
	plugins: [postcssLightDarkFunction()],
};
