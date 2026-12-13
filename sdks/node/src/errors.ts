/**
 * The SDK's errors. Every error is an `LamboxError`; `retryable` says whether repeating the same
 * request unchanged may succeed.
 */

import { ProtocolValueError } from "./model.js";
import { ApiError as ApiErrorBody, type ErrorCode } from "./types.js";

export class LamboxError extends Error {
  override name = "LamboxError";
  retryable = false;
}

/** The daemon answered with its error body. Branch on `code`, never on the message. */
export class ApiError extends LamboxError {
  override name = "ApiError";
  readonly code: ErrorCode;
  constructor(
    readonly status: number,
    readonly body: ApiErrorBody,
  ) {
    super(`${body.code} (${status}): ${body.message}`);
    this.code = body.code;
    this.retryable = body.retryable;
  }
}

/** Any other non-success HTTP answer, for example from the platform's proxy. */
export class HttpError extends LamboxError {
  override name = "HttpError";
  constructor(
    readonly status: number,
    readonly body: string,
  ) {
    super(`HTTP ${status}: ${body.slice(0, 300)}`);
    // The proxy answers 502 to 504 while a VM resumes, and 429 when the VM's endpoint is over
    // its request rate.
    this.retryable = status === 429 || (status >= 502 && status <= 504);
  }
}

/** The request did not complete: connection, TLS, timeout, or a dropped stream. */
export class TransportError extends LamboxError {
  override name = "TransportError";
  constructor(message: string, options?: ErrorOptions) {
    super(message, options);
    this.retryable = true;
  }
}

/** The AWS control plane refused or failed. `code` is the service's error code. */
export class AwsError extends LamboxError {
  override name = "AwsError";
  constructor(
    readonly code: string,
    message: string,
    options?: ErrorOptions,
  ) {
    super(`${code}: ${message}`, options);
  }
}

/** The daemon speaks a protocol version this SDK does not. */
export class ProtocolMismatch extends LamboxError {
  override name = "ProtocolMismatch";
  readonly olderSide: string;
  constructor(
    readonly daemon: number,
    supported: readonly [number, number],
  ) {
    const older = daemon < supported[0] ? "the lambox-init image" : "this SDK";
    super(`the daemon speaks protocol ${daemon}, and this SDK speaks ${supported[0]}-${supported[1]}. Update ${older}`);
    this.olderSide = older;
  }
}

/** A VM, an argument or a response was not what the SDK needs. */
export class InvalidError extends LamboxError {
  override name = "InvalidError";
}

/** The error for a non-success answer: the daemon's body when it is one, else HTTP. */
export function fromHttp(status: number, text: string): LamboxError {
  try {
    return new ApiError(status, ApiErrorBody.decode(JSON.parse(text)));
  } catch (e) {
    if (e instanceof SyntaxError || e instanceof ProtocolValueError) return new HttpError(status, text);
    throw e;
  }
}

/** The error for a failed AWS SDK call. */
export function fromAws(error: unknown): LamboxError {
  if (error instanceof LamboxError) return error;
  if (error instanceof Error) {
    const code = (error as { name?: string }).name ?? "Error";
    return new AwsError(code, error.message, { cause: error });
  }
  return new AwsError("Error", String(error));
}
