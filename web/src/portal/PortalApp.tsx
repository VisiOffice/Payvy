// The vendor portal: a separate little app for a company's vendors, kept
// apart from the company app's shell, session and navigation. Everything is
// under /portal.
import { useEffect, useRef, useState } from 'react';
import { Navigate, Route, Routes, useLocation, useNavigate } from 'react-router';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Center } from '@astryxdesign/core/Center';
import { Heading } from '@astryxdesign/core/Heading';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiKeysPage } from './ApiKeys';
import { InvoiceList, InvoicePage } from './Invoices';
import { UploadPage } from './Uploads';
import { PaymentList, PaymentPage } from './Payments';
import { PaymentDetailsPage } from './PaymentDetails';
import { PortalError, portal, type Whoami } from './api';

type State = { kind: 'loading' } | { kind: 'signed_out' } | { kind: 'signed_in'; me: Whoami };

export function PortalApp() {
  const [state, setState] = useState<State>({ kind: 'loading' });
  const location = useLocation();

  useEffect(() => {
    portal
      .me()
      .then((me) => setState({ kind: 'signed_in', me }))
      .catch(() => setState({ kind: 'signed_out' }));
  }, []);

  useEffect(() => {
    document.title = state.kind === 'signed_in' ? `${state.me.company.name} · Vendor portal` : 'Vendor portal';
  }, [state]);

  if (state.kind === 'loading') {
    return (
      <Center height="100%">
        <Spinner size="lg" label="Loading" />
      </Center>
    );
  }
  if (state.kind === 'signed_out' || location.pathname === '/portal/sign-in') {
    return (
      <Routes>
        <Route path="/portal/sign-in" element={<PortalSignIn onSignedIn={(me) => setState({ kind: 'signed_in', me })} />} />
        <Route path="*" element={<Navigate to="/portal/sign-in" replace />} />
      </Routes>
    );
  }
  return <PortalPages base="/portal" me={state.me} onSignedOut={() => setState({ kind: 'signed_out' })} />;
}

/** The portal's pages under `base`: `/portal` for a signed-in contact, and
 *  the preview's path for a person at the company (`Preview.tsx`), so both
 *  see the same pages. `nested` when a route of the company app already
 *  matched `base`, so the paths here are relative to it. */
export function PortalPages({
  base,
  nested = false,
  me,
  onSignedOut,
}: {
  base: string;
  nested?: boolean;
  me: Whoami;
  onSignedOut: () => void;
}) {
  const under = nested ? '' : base;
  return (
    <Routes>
      <Route path={`${under}/payments/:id`} element={<PaymentPage me={me} onSignedOut={onSignedOut} />} />
      <Route path={`${under}/payments`} element={<PaymentList me={me} onSignedOut={onSignedOut} />} />
      <Route path={`${under}/invoices/:id`} element={<InvoicePage me={me} onSignedOut={onSignedOut} />} />
      <Route path={`${under}/upload`} element={<UploadPage me={me} onSignedOut={onSignedOut} />} />
      <Route path={`${under}/payment-details`} element={<PaymentDetailsPage me={me} onSignedOut={onSignedOut} />} />
      <Route path={`${under}/api-keys`} element={<ApiKeysPage me={me} onSignedOut={onSignedOut} />} />
      <Route path={under || '/'} element={<InvoiceList me={me} onSignedOut={onSignedOut} />} />
      <Route path="*" element={<Navigate to={base} replace />} />
    </Routes>
  );
}

function Brand() {
  return (
    <div className="payvy-signin-brand">
      <div className="payvy-wordmark">
        Payvy<span>.</span>
      </div>
      <Text type="supporting">Vendor portal</Text>
    </div>
  );
}

/** Asks for a sign-in link, and opens one: the emailed link lands here with
 *  its token after `#`, which never leaves the browser until it's posted. */
function PortalSignIn({ onSignedIn }: { onSignedIn: (me: Whoami) => void }) {
  const navigate = useNavigate();
  const location = useLocation();
  const token = new URLSearchParams(location.hash.slice(1)).get('token');
  const [email, setEmail] = useState('');
  const [sent, setSent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [redeeming, setRedeeming] = useState(Boolean(token));
  const redeemed = useRef(false);

  useEffect(() => {
    // Once, even under StrictMode's double effect: a link works only once.
    if (!token || redeemed.current) return;
    redeemed.current = true;
    window.history.replaceState(null, '', '/portal/sign-in');
    portal
      .redeem(token)
      .then((me) => {
        onSignedIn(me);
        navigate('/portal', { replace: true });
      })
      .catch((e) => {
        setError(e instanceof PortalError ? e.message : 'Signing in failed. Try again.');
        setRedeeming(false);
      });
  }, [token, onSignedIn, navigate]);

  async function ask() {
    setError(null);
    try {
      setSent((await portal.requestLink(email)).message);
    } catch (e) {
      setError(e instanceof PortalError ? e.message : 'Something went wrong. Try again.');
    }
  }

  return (
    <Center height="100%">
      <div>
        <Brand />
        <Card width={420} maxWidth="calc(100vw - 32px)" padding={6}>
          {redeeming ? (
            <Spinner label="Signing in" />
          ) : (
            <VStack gap={4}>
              <Heading level={1}>Sign in</Heading>
              <Text type="supporting">
                Enter the email address the company added you with. We&apos;ll email you a link; there is no password.
              </Text>
              {error && <Banner status="error" title={error} />}
              {sent ? (
                <Banner status="success" title={sent} />
              ) : (
                <form
                  onSubmit={(e) => {
                    e.preventDefault();
                    void ask();
                  }}
                >
                  <VStack gap={3}>
                    <TextInput label="Email" type="email" value={email} onChange={setEmail} />
                    <Button label="Email me a link" variant="primary" width="100%" type="submit" isDisabled={!email.trim()} />
                  </VStack>
                </form>
              )}
            </VStack>
          )}
        </Card>
      </div>
    </Center>
  );
}


