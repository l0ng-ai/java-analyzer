interface Proxy<P extends Proxy<P, T>, T> {}

interface ProxyAvailable<T extends ProxyAvailable<T, P>, P> {}

class Query<P, T> {
    Query<P, T> where(String condition) { return this; }

    T first() { return null; }
}

class UserProxy implements Proxy<UserProxy, User> {}

class User implements ProxyAvailable<User, UserProxy> {
    String name() { return ""; }
}

// 第二个重载的上界里 `T` 没有实参可推，但 `Class<User>` 怎样都不是 `Proxy`，不适用
class Client {
    <P extends Proxy<P, T>, T extends ProxyAvailable<T, P>> Query<P, T> queryable(Class<T> type) { return null; }

    <P extends Proxy<P, T>, T> Query<P, T> queryable(P proxy) { return null; }
}

class Use {
    void run(Client client) {
        client.queryable(User.class)./*@members*/where("a")./*@after*/first()./*@entity*/name();
        client.queryable(new UserProxy()).where("a").first();
    }
}

//? complete members has where first
//? complete after has where first
//? complete entity has name
