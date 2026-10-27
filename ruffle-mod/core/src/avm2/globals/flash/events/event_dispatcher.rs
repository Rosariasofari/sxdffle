//! `flash.events.EventDispatcher` builtin/prototype

use crate::avm2::activation::Activation;
use crate::avm2::events;
use crate::avm2::function::FunctionArgs;
use crate::avm2::globals::slots::flash_events_event_dispatcher as slots;
use crate::avm2::object::{DispatchObject, Object, TObject as _};
use crate::avm2::parameters::ParametersExt;
use crate::avm2::value::Value;
use crate::avm2::{Avm2, Error};

/// Get an object's dispatch list, lazily initializing it if necessary.
fn dispatch_list<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Object<'gc>,
) -> Result<Object<'gc>, Error<'gc>> {
    match this.get_slot(slots::DISPATCH_LIST) {
        Value::Object(o) => Ok(o),
        _ => {
            let dispatch_list = DispatchObject::empty_list(activation);
            this.set_slot(slots::DISPATCH_LIST, dispatch_list.into(), activation)?;

            Ok(dispatch_list)
        }
    }
}

/// Implements `EventDispatcher.addEventListener`.
pub fn add_event_listener<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: FunctionArgs<'_, 'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    let dispatch_list = dispatch_list(activation, this)?;
    let event_type = args.get_string(activation, 0);
    let listener = args.get_function(activation, 1, "listener")?;
    let use_capture = args.get_bool(2);
    let priority = args.get_i32(3);
    // SXDffle 0.261166：真正尊重 `useWeakReference`。
    //
    // 上游这里是一句 TODO，结果所有监听器都是强引用。页游大量用
    // `addEventListener(type, fn, false, 0, true)` 注册一次性回调，
    // 闭包捕获的 `this` 把整棵显示树钉死在 GC 里。
    // SXDffle 0.261167：默认**不**降级。
    //
    // 0.261166 实测：游戏注册 17 万次监听，其中 9%（1.5 万）传了 true。
    // 真正降级后，这 1.5 万个闭包被 GC 回收 —— 退出战报后演武场不弹、
    // 按钮全部点不动。游戏依赖「引擎错误地强持有」这个 bug。
    //
    // 保留开关（调试面板「尊重 useWeakReference」），但要玩家自己承担后果。
    // 统计要记「游戏请求了什么」，而不是「我们最后用了什么」——
    // 否则开关一关，日志里永远是 0%，看不出游戏到底有没有用弱引用。
    let requested_weak = args.get_bool(4);
    let use_weak =
        requested_weak && ruffle_common::tune::get(ruffle_common::tune::WEAK_LISTENERS) != 0;
    // SXDffle：统计游戏到底用不用弱引用 —— 这是「能否靠弱引用拆掉 411MB 的
    // 显示数据」唯一的判据。如果全是 false，说明这条路不通，得换打法。
    crate::avm2::events::note_listener_add(requested_weak);

    dispatch_list
        .as_dispatch_mut(activation.gc())
        .expect("Internal properties should have what I put in them")
        .add_event_listener(event_type, priority, listener, use_capture, use_weak);

    Avm2::register_broadcast_listener(activation.context, this, event_type);

    Ok(Value::Undefined)
}

/// Implements `EventDispatcher.removeEventListener`.
pub fn remove_event_listener<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: FunctionArgs<'_, 'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    let dispatch_list = dispatch_list(activation, this)?;
    let event_type = args.get_string(activation, 0);
    let listener = args.get_function(activation, 1, "listener")?;
    let use_capture = args.get_bool(2);

    dispatch_list
        .as_dispatch_mut(activation.gc())
        .expect("Internal properties should have what I put in them")
        .remove_event_listener(event_type, listener, use_capture);

    Ok(Value::Undefined)
}

/// Implements `EventDispatcher.hasEventListener`.
pub fn has_event_listener<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: FunctionArgs<'_, 'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    let dispatch_list = dispatch_list(activation, this)?;
    let event_type = args.get_string(activation, 0);

    let does_have = dispatch_list
        .as_dispatch_mut(activation.gc())
        .expect("Internal properties should have what I put in them")
        .has_event_listener(event_type)
        .into();

    Ok(does_have)
}

/// Implements `EventDispatcher.willTrigger`.
pub fn will_trigger<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: FunctionArgs<'_, 'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    let dispatch_list = dispatch_list(activation, this)?;
    let event_type = args.get_string(activation, 0);

    if dispatch_list
        .as_dispatch_mut(activation.gc())
        .expect("Internal properties should have what I put in them")
        .has_event_listener(event_type)
    {
        return Ok(true.into());
    }

    let target = this.get_slot(slots::TARGET).as_object().unwrap_or(this);

    if let Some(parent) = events::parent_of(target) {
        return will_trigger(activation, Value::Object(parent), args);
    }

    Ok(false.into())
}

/// Implements `EventDispatcher.dispatchEvent`.
pub fn dispatch_event_internal<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: FunctionArgs<'_, 'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    let event = args.get_object(activation, 0, "event")?;

    // AS3-side typing guarantees that the event is actually an Event
    let event = event.as_event_object().unwrap();

    events::dispatch_event(activation, this, event, false);

    let not_canceled = !event.event().is_cancelled();
    Ok(not_canceled.into())
}
