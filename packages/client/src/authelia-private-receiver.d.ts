import type { Buffer } from 'node:buffer';

type Awaitable<T> = T | Promise<T>;
type PasswordAck = Readonly<{ released: true; authenticated: false }>;
type FactorAck = Readonly<{ private_input_ack: true; private_submit_ack: true }>;
type UseOperation = 'PASSWORD_USE' | 'FACTOR_USE';

export type Principal = Readonly<{ id: string }>;
export type OriginalWire = Readonly<{
  originalContextDigest: string;
  attachmentBindingDigest: string;
  originalDeadlineRef: string;
  peerNonce: string;
}>;
export type PrivateUseHeader = OriginalWire & Readonly<{
  version: 'authelia-native-private-pipe/v1';
  direction: 'host-to-native' | 'native-to-host';
  sequence: bigint;
  replyTo: bigint;
  operation: UseOperation;
  payloadLength: bigint;
}>;
export type PasswordRequest = Readonly<{
  requestId: string;
  attemptId: string;
  clientId: string;
  taskId: string;
  targetId: string;
  origin: string;
  recordId: 'authelia-owner';
  credentialType: 'password';
}>;
export type FactorBinding = Readonly<{
  version: 'authelia-private-factor/v2';
  origin: PasswordRequest['origin'];
  factor_request_ref: string;
  factor_attempt_ref: string;
  factor_grant_ref: string;
  original_password_request_ref: string;
  original_password_attempt_ref: string;
  principal_ref: string;
  task_ref: string;
  target_ref: string;
  target_generation: string;
  profile_ref: string;
  lease_ref: string;
  account_ref: string;
  source_ref: 'authelia-totp';
  issued_at_ms: number;
  expires_at_ms: number;
}>;
export type OriginalAttempt = Readonly<{
  wire: OriginalWire;
  passwordRequest: PasswordRequest;
  factorBinding: FactorBinding;
}>;
export type StableClock = Readonly<{
  source: 'stable-time';
  qualified: true;
  synchronized: true;
  timeMs: number;
  earliestMs: number;
  latestMs: number;
}>;
export type FactorAdmission = Readonly<{
  binding: FactorBinding;
  original_password_input_ack: true;
  original_password_submit_ack: true;
  otp_stage_ready: true;
  capture_safe: true;
  peer_input_fenced: true;
  lease_owned: true;
  current_principal_task: true;
  current_target_generation: true;
  source_effect_admitted: true;
}>;
export type CurrentFactor = FactorAdmission & Readonly<{ clock: StableClock }>;
export type TerminalResult =
  | Readonly<{ terminal: false; authenticated: false; released: false }>
  | Readonly<{ terminal: true; authenticated: true; released: true; evidenceId: string }>;

export interface NativePrivatePorts {
  isCurrent(original: OriginalWire): boolean;
  prepare(operation: UseOperation, requestLength: number, replyLength: number): Readonly<{
    request: PrivateUseHeader;
    reply: PrivateUseHeader;
  }>;
  /** Synchronous admitted carrier. Owns fixed endpoints, wait and original deadline. */
  exchange(frame: Buffer): Buffer;
  verifyPrivateReadiness(principal: Principal, request: PasswordRequest): Awaitable<boolean>;
  validatePassword(principal: Principal, request: PasswordRequest): Awaitable<boolean>;
  admitFactor(binding: FactorBinding): Awaitable<FactorAdmission>;
  assertFactorCurrent(binding: FactorBinding): CurrentFactor;
  readClock(binding: FactorBinding): StableClock;
  /** Independently qualified Native B3 observation. This receiver retains the first dispatched result, including uncertainty. */
  readTerminal(principal: Principal, request: PasswordRequest): Awaitable<TerminalResult>;
}

type PrivatePassword = Readonly<{ username: string; password: string }>;
type PrivateFactor = PrivatePassword & Readonly<{ validFrom: number; validUntil: number }>;
interface PasswordReceiver {
  validate(principal: Principal, request: PasswordRequest): Promise<boolean>;
  use(call: Readonly<{
    principal: Principal;
    request: PasswordRequest;
    credential: PrivatePassword;
    authorize: () => Awaitable<boolean>;
  }>): Promise<PasswordAck>;
  reconcile(call: Readonly<{ principal: Principal; request: PasswordRequest }>): Promise<TerminalResult>;
}

export interface PrivateReceiverAdapter {
  resolveReceiver(principal: Principal, request: PasswordRequest): Promise<Readonly<{
    receiver: PasswordReceiver;
    verifyPrivateReadiness: PasswordReceiver['validate'];
  }>>;
  admitFactor(binding: FactorBinding): Promise<FactorAdmission>;
  assertFactorCurrent(binding: FactorBinding): CurrentFactor;
  readClock(): StableClock;
  receiveFactor(call: Readonly<{
    value: PrivateFactor;
    binding: FactorBinding;
    assertFresh: () => Awaitable<boolean>;
  }>): Promise<FactorAck>;
  readTerminal(): Promise<TerminalResult>;
}

export function snapshotAutheliaOriginal(original: OriginalAttempt, allowedOrigin: string): OriginalAttempt;
export function createAutheliaPrivateReceiver(
  original: OriginalAttempt, native: NativePrivatePorts, allowedOrigin: string,
): Readonly<PrivateReceiverAdapter>;
