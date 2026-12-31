//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /unread/lombok.config
import shared.properties
//- /unread/shared.properties
lombok.accessors.fluent = true
//- /unread/Unread.java
package unread;

/** 读不到的配置可能改了生成的名字：`id()` 确实存在，不能报。 */
@lombok.Getter
class Unread {
    int id;

    int twice() { return id() + this.id; }
}
//? diag none
