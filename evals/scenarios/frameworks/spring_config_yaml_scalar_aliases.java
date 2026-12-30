//- /app/src/main/java/app/Settings.java
package app;
import org.springframework.beans.factory.annotation.Value;
class Settings {
    @Value("${/*@copy*/app.copy}") String copy;
    @Value("${/*@port*/server.port}") int port;
    @Value("${/*@list*/app.items[1]}") String item;
    @Value("${/*@bool*/app.active}") boolean active;
}
//- /app/src/main/java/org/springframework/beans/factory/annotation/Value.java
package org.springframework.beans.factory.annotation;
public @interface Value { String value(); }
//- /app/src/main/resources/application.yml
app:
  name: &name 'hello # world'
  /*@copydef*/copy: *name
  items:
    - &item 'x, y'
    - /*@itemdef*/*item
  enabled: &flag YES
  /*@booldef*/active: *flag
defaults:
  base-port: &port 8080
server:
  /*@portdef*/port: *port
//? def copy -> copydef
//? def port -> portdef
//? def list -> itemdef
//? def bool -> booldef
//? hover copy ~ "app.copy = hello # world"
//? hover port ~ "server.port = 8080"
//? hover list ~ "app.items[1] = x, y"
//? hover bool ~ "app.active = true"
//? diag none
