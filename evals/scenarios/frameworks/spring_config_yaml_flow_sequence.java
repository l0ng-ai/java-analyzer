//- /app/src/main/java/app/Settings.java
package app;
import org.springframework.beans.factory.annotation.Value;
class Settings {
    @Value("${/*@first*/app.hosts[0]}") String first;
    @Value("${/*@second*/app.hosts[1]}") String second;
    @Value("${/*@name*/app.objects[0].name}") String name;
    @Value("${/*@nested*/app.nested[0][1]}") int nested;
    @Value("${/*@missing*/app.hosts[9]}") String missing;
    @Value("${/*@control*/app.block[0]}") String control;
}

//- /app/src/main/java/org/springframework/beans/factory/annotation/Value.java
package org.springframework.beans.factory.annotation;
public @interface Value {
    String value();
}

//- /app/src/main/resources/application.yml
app:
  hosts: [/*@firstdef*/alpha, /*@seconddef*/"bravo, charlie"]
  objects: [{/*@namedef*/name: alice}]
  nested: [[1, /*@nesteddef*/2]]
  block:
    - /*@controldef*/ordinary

//? def first -> firstdef
//? def second -> seconddef
//? def name -> namedef
//? def nested -> nesteddef
//? def control -> controldef
//? hover second ~ "app.hosts[1] = bravo, charlie"
//? diag unresolved-config-property missing
//? diag only unresolved-config-property
