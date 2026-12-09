package fjls;

/** An error answer to a request (JSON-RPC error code + message). */
public final class LspException extends RuntimeException {
    public final int code;

    public LspException(int code, String message) {
        super(message, null, false, false);
        this.code = code;
    }
}
