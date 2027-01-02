use iced::widget::{button, container, mouse_area, row, text, tooltip};
use iced::{Alignment, Element, Length, Padding};

use crate::canvas::annotations::{
    AnnotationColor, AnnotationTool, ShapeKind, StrokeThickness, ToolbarSpawnKind,
};
use crate::ui::icons::{
    icon_only, icon_with_text, vertical_divider, IconTone, UiIcon,
};
use crate::ui::theme::{
    color_swatch_button, dock_button, floating_pill_container, hotkey_tooltip, pill_chip_container,
};

/// Команды второй узкой панели инструментов слоя `Пометки` и плавающей плашки форматирования текста.
#[derive(Debug, Clone)]
pub enum AnnotationBarAction {
    SelectTool(AnnotationTool),
    BeginToolDragOrSelect(ToolbarSpawnKind),
    SelectColor(AnnotationColor),
    CycleThickness,
    SetFontSize(f32),
    AdjustFontSize(f32),
    DeleteSelectedAnnotations,
    CommitTextEdit,
}

fn color_tooltip_ru(color: AnnotationColor) -> &'static str {
    match color {
        AnnotationColor::Amber => "Цвет: Янтарный",
        AnnotationColor::Emerald => "Цвет: Изумрудный",
        AnnotationColor::Sky => "Цвет: Голубой",
        AnnotationColor::Coral => "Цвет: Коралловый",
        AnnotationColor::Lavender => "Цвет: Лавандовый",
        AnnotationColor::Slate => "Цвет: Светло-серый",
    }
}

/// Узкая плавающая полоска инструментов Miro над нижним доком (все иконки — чистый вектор `resvg`, ноль `▯`).
pub fn view_annotation_toolbar<'a, Message: Clone + 'a>(
    active_tool: AnnotationTool,
    active_color: AnnotationColor,
    active_thickness: StrokeThickness,
    hand_pan_active: bool,
    is_light: bool,
    map_msg: fn(AnnotationBarAction) -> Message,
) -> Element<'a, Message> {
    let eff_tool = if hand_pan_active {
        AnnotationTool::Hand
    } else {
        active_tool
    };

    let tone_for = |active: bool| {
        if active {
            IconTone::OnAccentWhite
        } else {
            IconTone::AdaptivePrimary
        }
    };

    let btn_select = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::Cursor,
            "Курсор",
            13,
            12,
            tone_for(eff_tool == AnnotationTool::Select),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(eff_tool == AnnotationTool::Select))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Select,
        ))),
        "Курсор и выделение (V)",
        tooltip::Position::Top,
    );

    let btn_hand = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::Hand,
            "Рука",
            13,
            12,
            tone_for(eff_tool == AnnotationTool::Hand),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(eff_tool == AnnotationTool::Hand))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Hand,
        ))),
        "Режим «Рука» (H / Пробел+ЛКМ)",
        tooltip::Position::Top,
    );

    // Кнопки «Стикер» и «Текст» срабатывают сразу на зажатие ЛКМ (`mouse_area::on_press`),
    // позволяя вытаскивать стикер прямо с панели на холст (Drag & Drop как в Miro)!
    let sticky_active = eff_tool == AnnotationTool::StickyNote;
    let btn_sticky = hotkey_tooltip(
        mouse_area(
            container(icon_with_text(
                UiIcon::Sticky,
                "Стикер",
                13,
                12,
                tone_for(sticky_active),
                is_light,
            ))
            .padding([5, 9])
            .style(pill_chip_container(sticky_active)),
        )
        .on_press(map_msg(AnnotationBarAction::BeginToolDragOrSelect(
            ToolbarSpawnKind::StickyNote,
        ))),
        "Стикер — клик или перетаскивание (N)",
        tooltip::Position::Top,
    );

    let text_active = eff_tool == AnnotationTool::PlainText;
    let btn_text = hotkey_tooltip(
        mouse_area(
            container(icon_with_text(
                UiIcon::Text,
                "Текст",
                13,
                12,
                tone_for(text_active),
                is_light,
            ))
            .padding([5, 9])
            .style(pill_chip_container(text_active)),
        )
        .on_press(map_msg(AnnotationBarAction::BeginToolDragOrSelect(
            ToolbarSpawnKind::PlainText,
        ))),
        "Текст — клик или перетаскивание (T)",
        tooltip::Position::Top,
    );

    let arrow_active = eff_tool == AnnotationTool::SmartArrow;
    let btn_arrow = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::ArrowUpRight,
            "Стрелка",
            13,
            12,
            tone_for(arrow_active),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(arrow_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::SmartArrow,
        ))),
        "Умная стрелка с привязкой (A)",
        tooltip::Position::Top,
    );

    let rect_active = eff_tool == AnnotationTool::Shape(ShapeKind::Rectangle);
    let btn_rect = hotkey_tooltip(
        button(icon_only(
            UiIcon::Rect,
            15,
            tone_for(rect_active),
            is_light,
        ))
        .padding([5, 8])
        .style(dock_button(rect_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Shape(ShapeKind::Rectangle),
        ))),
        "Прямоугольник (S · с Shift — квадрат)",
        tooltip::Position::Top,
    );

    let circle_active = eff_tool == AnnotationTool::Shape(ShapeKind::Ellipse);
    let btn_circle = hotkey_tooltip(
        button(icon_only(
            UiIcon::Circle,
            15,
            tone_for(circle_active),
            is_light,
        ))
        .padding([5, 8])
        .style(dock_button(circle_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Shape(ShapeKind::Ellipse),
        ))),
        "Круг / Овал (с Shift — ровный круг)",
        tooltip::Position::Top,
    );

    let frame_active = eff_tool == AnnotationTool::Shape(ShapeKind::HighlightFrame);
    let btn_frame = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::Frame,
            "Рамка",
            13,
            12,
            tone_for(frame_active),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(frame_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Shape(ShapeKind::HighlightFrame),
        ))),
        "Выделяющая рамка области",
        tooltip::Position::Top,
    );

    let pen_active = eff_tool == AnnotationTool::FreehandPen;
    let btn_pen = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::Pen,
            "Маркер",
            13,
            12,
            tone_for(pen_active),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(pen_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::FreehandPen,
        ))),
        "Свободный маркер (P)",
        tooltip::Position::Top,
    );

    let eraser_active = eff_tool == AnnotationTool::Eraser;
    let btn_eraser = hotkey_tooltip(
        button(icon_with_text(
            UiIcon::Eraser,
            "Ластик",
            13,
            12,
            tone_for(eraser_active),
            is_light,
        ))
        .padding([5, 9])
        .style(dock_button(eraser_active))
        .on_press(map_msg(AnnotationBarAction::SelectTool(
            AnnotationTool::Eraser,
        ))),
        "Ластик пометок (E)",
        tooltip::Position::Top,
    );

    let mut bar = row![
        btn_select,
        btn_hand,
        btn_sticky,
        btn_text,
        btn_arrow,
        btn_rect,
        btn_circle,
        btn_frame,
        btn_pen,
        btn_eraser,
        vertical_divider(),
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    for color_opt in AnnotationColor::ALL {
        let swatch = hotkey_tooltip(
            button(text(" ").size(10))
                .width(Length::Fixed(18.0))
                .height(Length::Fixed(18.0))
                .style(color_swatch_button(
                    color_opt.stroke_color(1.0),
                    active_color == color_opt,
                ))
                .on_press(map_msg(AnnotationBarAction::SelectColor(color_opt))),
            color_tooltip_ru(color_opt),
            tooltip::Position::Top,
        );
        bar = bar.push(swatch);
    }

    let thickness_btn = hotkey_tooltip(
        button(text(active_thickness.label_ru()).size(11))
            .padding([4, 8])
            .style(dock_button(false))
            .on_press(map_msg(AnnotationBarAction::CycleThickness)),
        "Толщина линии (клик — сменить)",
        tooltip::Position::Top,
    );

    bar = bar.push(vertical_divider()).push(thickness_btn);

    container(bar)
        .padding(Padding::from([5, 10]))
        .style(floating_pill_container)
        .into()
}

pub fn tool_hint_ru(tool: AnnotationTool) -> &'static str {
    match tool {
        AnnotationTool::Select => {
            "Курсор (V): выделение фото и пометок · 2× клик по стикеру — ввод текста прямо на месте"
        }
        AnnotationTool::Hand => {
            "Рука (H / Пробел+ЛКМ): безопасное перемещение по холсту мышью или тачпадом"
        }
        AnnotationTool::StickyNote => {
            "Стикер (N): перетащите с панели на холст (или кликните), чтобы сразу печатать заметку"
        }
        AnnotationTool::PlainText => {
            "Текст (T): перетащите с панели на холст (или кликните), чтобы печатать подпись на месте"
        }
        AnnotationTool::SmartArrow => {
            "Умная стрелка (A): протяните между фото/стикерами — стрелка привяжется к ним"
        }
        AnnotationTool::Shape(ShapeKind::Rectangle) => {
            "Прямоугольник (S): протяните рамку (с Shift — ровный квадрат)"
        }
        AnnotationTool::Shape(ShapeKind::Ellipse) => {
            "Круг / Овал: протяните область (с Shift — ровный круг)"
        }
        AnnotationTool::Shape(ShapeKind::HighlightFrame) => {
            "Выделяющая рамка: полупрозрачный акцентный блок поверх участка"
        }
        AnnotationTool::FreehandPen => "Маркер (P): рисуйте зажатой ЛКМ поверх холста и фото",
        AnnotationTool::Eraser => {
            "Ластик (E): проведите зажатой ЛКМ по штрихам, стрелкам или стикерам для удаления"
        }
    }
}
