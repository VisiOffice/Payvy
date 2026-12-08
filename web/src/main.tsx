import { lazy, StrictMode, Suspense } from 'react';
import { createRoot } from 'react-dom/client';
import { BrowserRouter } from 'react-router';
import { AppearanceProvider } from './Appearance';
import { LinkProvider } from '@astryxdesign/core/Link';
import { ToastViewport } from '@astryxdesign/core/Toast';
import { RouterLink } from './RouterLink';
import { App } from './App';
import './styles.css';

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
