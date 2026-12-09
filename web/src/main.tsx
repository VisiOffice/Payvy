import { lazy, StrictMode, Suspense } from 'react';
import { createRoot } from 'react-dom/client';
import { BrowserRouter } from 'react-router';
import { AppearanceProvider } from './Appearance';
import { LinkProvider } from '@astryxdesign/core/Link';
import { ToastViewport } from '@astryxdesign/core/Toast';
import { RouterLink } from './RouterLink';
import { App } from './App';
import './styles.css';

// The app is published on every merge, and each build names its page chunks by
// content. A tab opened before a publish still asks for the old names; the
// host answers those with index.html, so the page comes up blank. Load the
// new build once when that happens. The stamp stops a loop if a chunk is
// really missing: a second failure within a minute is left to show.
window.addEventListener('vite:preloadError', (event) => {
  const key = 'payvy.chunk-reload';
  const last = Number(sessionStorage.getItem(key) ?? 0);
  if (Date.now() - last < 60_000) return;
  sessionStorage.setItem(key, String(Date.now()));
  event.preventDefault();
  window.location.reload();
});

// The vendor portal is its own app under /portal: none of the company app's
// shell, session or navigation is loaded there.
const PortalApp = lazy(() => import('./portal/PortalApp').then((m) => ({ default: m.PortalApp })));
const inPortal = window.location.pathname === '/portal' || window.location.pathname.startsWith('/portal/');

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <BrowserRouter>
      <AppearanceProvider>
        <LinkProvider component={RouterLink}>
          <ToastViewport position="bottomEnd">
            {inPortal ? (
              <Suspense fallback={null}>
                <PortalApp />
              </Suspense>
            ) : (
              <App />
            )}
          </ToastViewport>
        </LinkProvider>
      </AppearanceProvider>
    </BrowserRouter>
  </StrictMode>,
);
