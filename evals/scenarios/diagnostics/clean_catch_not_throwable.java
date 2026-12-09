// Throwable 子类、合法的多重 catch、带类型变量上界的形参都不该报 type-mismatch；
// 类型未知 / 含类型参数 / 层次结构不可靠时一律放过，避免误报。
import java.io.IOException;

class CleanCatchNotThrowable {
    void io() throws IOException { throw new IOException(); }

    void exception() { try { } catch (Exception e) { } }
    void runtimeException() { try { } catch (RuntimeException e) { } }
    void ioException() { try { io(); } catch (IOException e) { } }
    void legalMulti() { try { } catch (Exception | Error e) { } }
    void ioMulti() { try { io(); } catch (IOException | RuntimeException e) { } }
    <T extends Throwable> void typeParam() { try { } catch (T e) { } }
}
//? diag none
