import {createRoot} from 'react-dom/client';
import {applyAppearanceToRoot, normalizeColorMode, normalizeTheme} from './lib/appearance';
import {NativeSetupReview} from './pages/NativeSetupReview';
import './setup-review.css';

const root = document.getElementById('root');
const payload = document.getElementById('setup-review-listing');
const corePayload = document.getElementById('setup-review-core-review');
const interactive = document.getElementById('setup-review-native-input') !== null;
if (root && payload instanceof HTMLTemplateElement) {
  const appearance = document.documentElement.dataset;
  applyAppearanceToRoot(document.documentElement, {
    theme: normalizeTheme(appearance.theme),
    colorMode: normalizeColorMode(appearance.colorMode),
  });

  let listing: unknown = null;
  let coreReview: string | null = null;
  let invalidCoreReview = false;
  // The owner can embed only base64, so the JSON cannot terminate its HTML node.
  const encoded = payload.content.textContent ?? '';
  payload.remove();
  try {
    listing = JSON.parse(decodeReviewText(encoded));
  } catch {
    // An absent/invalid listing renders the same closed error state.
  }

  if (corePayload !== null) {
    corePayload.remove();
    try {
      if (!(corePayload instanceof HTMLTemplateElement)) {
        throw new Error('invalid Core review template');
      }
      coreReview = decodeReviewText(corePayload.content.textContent ?? '');
      if (!coreReview) throw new Error('empty Core review');
    } catch {
      // Never leave the Setup confirmation enabled when Core details failed to render.
      invalidCoreReview = true;
    }
  }
  createRoot(root).render(<NativeSetupReview listing={invalidCoreReview ? null : listing}
    coreReview={coreReview} interactive={interactive} />);
}

function decodeReviewText(encoded: string): string {
  const maximum = 4 * 1024 * 1024;
  if (!encoded || encoded.length > Math.ceil(maximum / 3) * 4
      || /[^A-Za-z0-9+/=]/.test(encoded)) throw new Error('invalid review encoding');
  const bytes = Uint8Array.from(atob(encoded), (byte) => byte.charCodeAt(0));
  if (bytes.length > maximum) throw new Error('invalid review length');
  return new TextDecoder('utf-8', {fatal: true}).decode(bytes);
}
