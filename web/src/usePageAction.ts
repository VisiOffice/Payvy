import { useEffect, useEffectEvent, useRef } from 'react';
import { useLocation, useNavigate } from 'react-router';

export type PageAction = 'upload' | 'add-vendor' | 'start-request' | 'record-credit';

/** Consume a menu action once, including when its page is already open. */
export function usePageAction(action: PageAction, open: () => void) {
  const location = useLocation();
  const navigate = useNavigate();
  const consumed = useRef<string | null>(null);
  const onOpen = useEffectEvent(open);
  useEffect(() => {
    if (location.state?.action !== action || consumed.current === location.key) return;
    consumed.current = location.key;
    const { action: _, ...state } = location.state;
    void navigate({ pathname: location.pathname, search: location.search, hash: location.hash }, { replace: true, state });
    onOpen();
  }, [location, navigate, action]);
}
