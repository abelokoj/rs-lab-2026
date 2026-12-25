//! Host objects, and values that cross between Rust and scripts.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rupdf_core::Limits;
use rupdf_js::{Class, Object, RefusingHost, Runtime, ScriptError, Value};

struct Field {
    name: String,
    value: RefCell<Value>,
}

struct Doc {
    fields: Vec<(String, Object)>,
    dirty: Cell<bool>,
}

fn field_class() -> Class<Field> {
    Class::<Field>::new("Field")
        .property("name", |field, _| Ok(field.name.as_str().into()))
        .writable(
            "value",
            |field, _| Ok(field.value.borrow().clone()),
            |field, _, value| {
                if value.is_nullish() {
                    return Err(ScriptError::type_error("a field needs a value"));
                }
                field.value.replace(value.clone());
                Ok(())
            },
        )
        .method("describe", 1, |field, scope, arguments| {
            let prefix = scope.to_text(arguments.first().unwrap_or(&Value::Undefined))?;
            Ok(format!("{prefix}{}", field.name).into())
        })
}

fn doc_class() -> Class<Doc> {
    Class::<Doc>::new("Doc")
        .writable(
            "dirty",
            |doc, _| Ok(doc.dirty.get().into()),
            |doc, _, value| {
                doc.dirty.set(value.is_truthy());
                Ok(())
            },
        )
        .method("getField", 1, |doc, scope, arguments| {
            let name = scope.to_text(arguments.first().unwrap_or(&Value::Undefined))?;
            let found = doc.fields.iter().find(|(known, _)| *known == name);
            Ok(found.map(|(_, field)| field.clone()).into())
        })
}

/// A runtime whose global object is a document with the field `total`.
fn document() -> (Runtime, Rc<Doc>, Object) {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).expect("create test runtime");
    runtime
        .register(&field_class())
        .expect("register field class");
    let field = Field {
        name: "total".to_owned(),
        value: RefCell::new(1.into()),
    };
    let field = runtime
        .enter(|scope| scope.create(field))
        .expect("create field host object");
    let doc = Doc {
        fields: vec![("total".to_owned(), field.clone())],
        dirty: Cell::new(false),
    };
    let doc = runtime
        .set_global_object(&doc_class(), doc)
        .expect("set global doc object");
    (runtime, doc, field)
}

#[test]
fn scripts_use_host_objects() {
    let (mut runtime, doc, field) = document();
    let mut run = |source: &str| runtime.evaluate("test", source);
    assert_eq!(run("this.getField('total').name"), Ok("total".into()));
    assert_eq!(
        run("getField('total').value += 4; getField('total').value"),
        Ok(5.into())
    );
    assert_eq!(
        run("getField('total') === getField('total')"),
        Ok(true.into())
    );
    assert_eq!(run("getField('none')"), Ok(Value::Null));
    assert_eq!(
        run("getField('total').describe('the ')"),
        Ok("the total".into())
    );
    assert_eq!(run("dirty = 1; this.dirty"), Ok(true.into()));
    assert!(doc.dirty.get());
    let field = runtime
        .enter(|scope| scope.host_value::<Field>(&field))
        .unwrap();
    assert_eq!(*field.value.borrow(), 5.into());
}

#[test]
fn errors_become_exceptions() {
    let (mut runtime, ..) = document();
    let mut run = |source: &str| runtime.evaluate("test", source);
    let caught = "try { getField('total').value = null; } catch (e) { e.name + ': ' + e.message }";
    assert_eq!(run(caught), Ok("TypeError: a field needs a value".into()));
    assert!(matches!(
        run("getField('total').describe.call({}, 'x')"),
        Err(ScriptError::Thrown { name, .. }) if name == "TypeError"
    ));
    // A property without a setter keeps its value.
    assert_eq!(
        run("getField('total').name = 'x'; getField('total').name"),
        Ok("total".into())
    );
    assert!(run("'use strict'; getField('total').name = 'x'").is_err());
    assert!(run("new Field()").is_err());
}

#[test]
fn custom_error_names_reach_the_script() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    let refuse = runtime
        .enter(|scope| scope.function("refuse", 0, |_, _| Err(ScriptError::not_allowed("this"))))
        .unwrap();
    runtime.set_global("refuse", &refuse.into()).unwrap();
    assert_eq!(
        runtime.evaluate("test", "try { refuse() } catch (e) { String(e) }"),
        Ok("NotAllowedError: this is not allowed here".into())
    );
    assert_eq!(
        runtime.evaluate("test", "refuse()"),
        Err(ScriptError::not_allowed("this"))
    );
}

#[test]
fn limits_pass_through_host_functions() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    let stop = runtime
        .enter(|scope| scope.function("stop", 0, |_, _| Err(ScriptError::Cancelled)))
        .unwrap();
    runtime.set_global("stop", &stop.into()).unwrap();
    let source = "for (;;) { try { stop(); } catch (e) {} }";
    assert_eq!(
        runtime.evaluate("test", source),
        Err(ScriptError::Cancelled)
    );
}

#[test]
fn rust_calls_functions() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    let Ok(Value::Object(add)) =
        runtime.evaluate("test", "(function (a) { return this.base + a; })")
    else {
        panic!("a function is an object");
    };
    let Ok(this) = runtime.evaluate("test", "({base: 40})") else {
        panic!("an object literal")
    };
    assert_eq!(runtime.call(&add, &this, &[2.into()]), Ok(42.into()));
    let Value::Object(object) = this else {
        panic!("an object literal")
    };
    assert!(runtime.call(&object, &Value::Undefined, &[]).is_err());
}

#[test]
fn host_functions_call_back() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    let twice = runtime
        .enter(|scope| {
            scope.function("twice", 2, |scope, arguments| {
                let [Value::Object(function), value] = arguments else {
                    return Err(ScriptError::type_error(
                        "twice needs a function and a value",
                    ));
                };
                let once = scope.call(function, &Value::Undefined, std::slice::from_ref(value))?;
                scope.call(function, &Value::Undefined, &[once])
            })
        })
        .unwrap();
    runtime.set_global("twice", &twice.into()).unwrap();
    assert_eq!(
        runtime.evaluate("test", "twice(x => x * 3, 2)"),
        Ok(18.into())
    );
    assert!(runtime.evaluate("test", "twice()").is_err());
}

#[test]
fn objects_have_properties_and_dates() {
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    runtime
        .enter(|scope| {
            let object = scope.object()?;
            scope.set(&object, "a", &Value::Array(vec![1.into(), 2.into()]))?;
            assert_eq!(scope.keys(&object)?, ["a"]);
            assert_eq!(scope.get(&object, "missing")?, Value::Undefined);
            let date = scope.date(86_400_000.0)?;
            assert_eq!(scope.date_value(&date), Some(86_400_000.0));
            assert_eq!(scope.date_value(&object), None);
            scope.set(&object, "when", &date.into())?;
            let global = scope.global();
            scope.set(&global, "o", &object.into())
        })
        .unwrap();
    assert_eq!(
        runtime.evaluate("test", "o.a[1] + ' ' + o.when.toISOString()"),
        Ok("2 1970-01-02T00:00:00.000Z".into())
    );
}

#[test]
fn unreachable_host_values_are_freed() {
    struct Counted(Rc<Cell<u32>>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let dropped = Rc::new(Cell::new(0));
    let counter = dropped.clone();
    let class =
        Class::<Counted>::new("Counted").constructor(0, move |_, _| Ok(Counted(counter.clone())));
    let mut runtime = Runtime::new(&Limits::default(), RefusingHost).unwrap();
    runtime.register(&class).unwrap();
    runtime
        .evaluate("test", "for (let i = 0; i < 10; i++) new Counted()")
        .unwrap();
    drop(runtime);
    assert_eq!(dropped.get(), 10);
}
