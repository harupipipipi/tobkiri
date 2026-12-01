import {useState} from 'react';
import {parseDefaultsSetupState, type DefaultsSetupState} from '@/src/lib/defaultsSetupContract';
import {DefaultsReview} from './DefaultsReview';

/** Render the host-owned candidate and its existing confirmation controls. */
export function NativeSetupReview({listing, interactive = false, coreReview = null}: {
  readonly listing: unknown;
  readonly interactive?: boolean;
  readonly coreReview?: string | null;
}) {
  const [reviewed, setReviewed] = useState(false);
  let setup: DefaultsSetupState | null = null;
  try {
    setup = parseDefaultsSetupState(listing);
  } catch {
    return <DefaultsReview setup={null} reviewed={false} activating={false}
      error="The Setup review could not be displayed." readOnly />;
  }
  const canConfirm = interactive && setup.state === 'review_required';
  return <main className={coreReview === null ? undefined : 'native-setup-review-stack'}>
    {coreReview !== null && <section className="native-core-review"
      aria-labelledby="native-core-review-title" data-native-core-review>
      <h2 id="native-core-review-title">Core Profile review</h2>
      <p className="native-core-review__description">
        Review the complete Core Profile and permission details. The Setup confirmation below
        applies to this review and the activation details.
      </p>
      <pre tabIndex={0} aria-label="Complete Core Profile review details">{coreReview}</pre>
    </section>}
    <DefaultsReview setup={setup} reviewed={reviewed} activating={false}
      error={null} readOnly={!canConfirm} nativeConfirmation={canConfirm}
      nativeCoreReview={coreReview !== null}
      onReviewedChange={canConfirm ? setReviewed : undefined} />
  </main>;
}
